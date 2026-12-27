use super::*;
use crate::lsp::applicability_cache::ApplicabilityCache;
use crate::lsp::registry::servers_with_root_marker;
use crate::lsp::roots::RootPathMode;

fn config(root: &Path) -> Config {
    Config {
        project_root: Some(root.to_path_buf()),
        ..Config::default()
    }
}

fn scan(root: &Path, config: &Config) -> ApplicabilityWalk {
    walk_applicable_area_uncached(
        root,
        None,
        config,
        Instant::now() + Duration::from_secs(30),
        200_000,
        RootPathMode::WalkEntry,
        false,
        &[],
    )
    .unwrap()
}

#[test]
fn dotnet_workspace_roots_refresh_when_a_named_solution_appears_or_disappears() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let src = root.join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("Program.cs"), "").unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let lookup = || {
        cache
            .walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(30),
                || Ok(scan(&root, &config)),
            )
            .unwrap()
    };

    assert!(lookup().candidates.is_empty());
    // A walk isn't kept when something that it read outside the project, such
    // as Git's settings, changed meanwhile or couldn't be read. Without a kept
    // walk there are no names to match the new file against.
    for _ in 0..50 {
        if cache.metrics(&root).hits > 0 {
            break;
        }
        lookup();
    }
    assert!(cache.metrics(&root).hits > 0, "no walk was kept");
    let solution = root.join("MyApp.SLNX");
    std::fs::write(&solution, "").unwrap();
    assert_eq!(
        cache.invalidate_batch(&root, std::slice::from_ref(&solution), false),
        Some(InvalidationCause::SelectionInput)
    );
    assert!(lookup().candidates.iter().any(|candidate| {
        candidate.key.kind == ServerKind::CSharp && candidate.key.root == root
    }));

    std::fs::remove_file(&solution).unwrap();
    cache.invalidate_batch(&root, &[solution], false);
    assert!(lookup().candidates.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "set AFT_APPLICABILITY_MEASURE_ROOTS and run alone for a live heap measurement"]
fn applicability_snapshot_retained_bytes() {
    let paths = std::env::var_os("AFT_APPLICABILITY_MEASURE_ROOTS").unwrap();
    let mut samples = Vec::new();
    for path in std::env::split_paths(&paths) {
        let root = path.canonicalize().unwrap();
        let config = config(&root);
        let cache = ApplicabilityCache::default();
        let deadline = || Instant::now() + Duration::from_secs(60);
        let walk = cache
            .walk(&root, &config, deadline(), || Ok(scan(&root, &config)))
            .unwrap();
        let entries = walk.entries();
        drop(walk);
        drop(
            cache
                .walk(&root, &config, deadline(), || panic!("expected a snapshot"))
                .unwrap(),
        );
        let mut hits = [Duration::ZERO; 101];
        for sample in &mut hits {
            let deadline = deadline();
            let start = Instant::now();
            let hit = cache
                .walk(&root, &config, deadline, || panic!("expected a snapshot"))
                .unwrap();
            *sample = start.elapsed();
            drop(hit);
        }
        hits.sort_unstable();
        let hit_p50_ns = hits[50].as_nanos();
        let hit_p95_ns = hits[95].as_nanos();
        let dependencies = cache.metrics(&root).dependency_count;
        // The returned walk is gone, so the cache is the sole owner of its
        // file index and watcher bookkeeping.
        println!("applicability_snapshot root={}", root.display());
        let charged_bytes = cache.retained_bytes_for_test();
        let bytes = cache.measure_retained_heap();
        assert!(bytes > 0);
        samples.push(bytes);
        println!(
            "applicability_snapshot root={} entries={entries} dependencies={dependencies} retained_bytes={bytes} charged_bytes={charged_bytes} hit_p50_ns={hit_p50_ns} hit_p95_ns={hit_p95_ns}",
            root.display()
        );
    }
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let n = samples.len();
    let p50 = samples[(n * 50).div_ceil(100) - 1];
    let p95 = samples[(n * 95).div_ceil(100) - 1];
    println!("applicability_snapshot samples={n} p50_bytes={p50} p95_bytes={p95}");
}

fn signature(walk: &ApplicabilityWalk) -> Vec<String> {
    let mut result: Vec<_> = walk
        .candidates
        .iter()
        .map(|candidate| {
            format!(
                "{:?} {} {}",
                candidate.key.kind,
                candidate.key.root.display(),
                candidate.source_file.display()
            )
        })
        .chain(walk.markers.iter().map(|(kind, (_, root, marker))| {
            format!("marker {kind:?} {} {marker}", root.display())
        }))
        .collect();
    result.sort();
    result
}

/// The parts of a walk that do not depend on directory listing order: the
/// selected server keys with their definitions, and the server kinds with a
/// root marker. Which file is recorded for a key or marker follows listing
/// order, so only its existence is checked.
fn canonical(walk: &ApplicabilityWalk) -> (Vec<String>, Vec<String>) {
    for candidate in &walk.candidates {
        assert!(
            candidate.source_file.is_file(),
            "recorded file {} for {:?} no longer exists",
            candidate.source_file.display(),
            candidate.key
        );
    }
    for (kind, (_, dir, name)) in &walk.markers {
        assert!(
            dir.join(name).is_file(),
            "recorded {kind:?} marker {} no longer exists",
            dir.join(name).display()
        );
    }
    let mut keys: Vec<_> = walk
        .candidates
        .iter()
        .map(|candidate| {
            format!(
                "{:?} {} {:?}",
                candidate.key.kind,
                candidate.key.root.display(),
                candidate.definition
            )
        })
        .collect();
    keys.sort();
    let mut markers: Vec<_> = walk
        .markers
        .keys()
        .map(|kind| format!("{kind:?}"))
        .collect();
    markers.sort();
    (keys, markers)
}

fn measured<T>(f: impl FnOnce() -> T) -> (T, Vec<PathBuf>, Duration) {
    crate::path_identity::CANONICALIZE_CALLS.with(|calls| *calls.borrow_mut() = Some(Vec::new()));
    let start = Instant::now();
    let result = f();
    let elapsed = start.elapsed();
    let calls =
        crate::path_identity::CANONICALIZE_CALLS.with(|calls| calls.borrow_mut().take().unwrap());
    (result, calls, elapsed)
}

#[cfg(feature = "wasm-grammars")]
#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the built or published artifact"]
fn slang_server_discovers_confirmed_verilog_after_grammar_storage_changes() {
    let artifact = std::env::var_os("AFT_TEST_SYSTEMVERILOG_WASM").unwrap();
    let manifest = aft_parse::grammar::manifest("systemverilog").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path()).join("project");
    let storage = root.with_file_name("storage");
    std::fs::create_dir(&root).unwrap();
    let files = [
        ("proof.v", "Theorem t : True. Proof. exact I. Qed.\n", false),
        ("defines.vh", "`define WIDTH 8\n", false),
        ("rtl.v", "module rtl; endmodule\n", true),
        ("header.vh", "package types; endpackage\n", true),
    ];
    for (name, source, _) in files {
        std::fs::write(root.join(name), source).unwrap();
    }
    let mut empty = Config {
        storage_dir: Some(storage),
        cache_dir: Some(root.with_file_name("empty-cache")),
        ..config(&root)
    };
    let mut populated = Config {
        cache_dir: Some(root.with_file_name("populated-cache")),
        ..empty.clone()
    };
    for config in [&mut empty, &mut populated] {
        std::fs::create_dir(config.cache_dir.as_ref().unwrap()).unwrap();
        let warning = aft_db::reader_floor::prepare_cache_root_for_test(config);
        assert!(warning.is_none(), "{warning:?}");
    }
    let switched_root_cache = ApplicabilityCache::default();
    let unchanged_root_cache = ApplicabilityCache::default();
    let discover = |cache: &ApplicabilityCache, config: &Config| {
        cache
            .walk(
                &root,
                config,
                Instant::now() + Duration::from_secs(30),
                || Ok(scan(&root, config)),
            )
            .unwrap()
    };
    for (cache, config) in [
        (&switched_root_cache, &empty),
        (&unchanged_root_cache, &populated),
    ] {
        assert!(discover(cache, config).candidates.is_empty());
        assert!(discover(cache, config).candidates.is_empty());
        assert_eq!(cache.metrics(&root).full_walks, 1, "cache the initial miss");
    }

    let grammars = aft_base::cache_location::cache_root(&populated).join("grammars");
    std::fs::create_dir_all(&grammars).unwrap();
    std::fs::copy(artifact, grammars.join(format!("{}.wasm", manifest.sha256))).unwrap();
    // Check the switched root first, before any walk loads the grammar into memory.
    let walk = discover(&switched_root_cache, &populated);
    assert_eq!(walk.candidates.len(), 1, "{:?}", signature(&walk));
    assert_eq!(switched_root_cache.metrics(&root).full_walks, 2);
    assert_eq!(
        canonical(&discover(&unchanged_root_cache, &populated)),
        canonical(&walk)
    );
    let candidate = &walk.candidates[0];
    assert_eq!(candidate.key.kind, ServerKind::SlangServer);
    assert_eq!(candidate.key.root, root);
    assert!(
        candidate.source_file == root.join("rtl.v")
            || candidate.source_file == root.join("header.vh"),
        "{:?}",
        candidate.source_file
    );
    for (name, _, confirmed) in files {
        assert_eq!(
            !servers_for_file(&root.join(name), &populated).is_empty(),
            confirmed,
            "{name}"
        );
    }
}

#[test]
fn scoped_applicability_walk_keeps_rust_workspace_inside_session_root() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let sibling = temp.path().join("sibling-checkout");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir_all(sibling.join("src")).unwrap();
    std::fs::write(
        sibling.join("Cargo.toml"),
        "[package]\nname = \"sibling\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let file = sibling.join("src/lib.rs");
    std::fs::write(&file, "pub fn sibling() {}\n").unwrap();
    let scope = Some(std::slice::from_ref(&file));

    let external = walk_applicable_area(&project, scope, &config(&project), None).unwrap();
    assert!(external.candidates.is_empty());

    let local = walk_applicable_area(&sibling, scope, &config(&sibling), None).unwrap();
    assert_eq!(local.candidates.len(), 1);
    assert_eq!(local.candidates[0].key.kind, ServerKind::Rust);
    assert_eq!(
        local.candidates[0].key.root,
        crate::path_identity::canonicalize_normalized(&sibling)
    );
}

#[test]
fn applicability_walk_plain_files_have_no_per_file_realpath() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    std::fs::write(root.join("biome.json"), r#"{"files":{"includes":["**"]}}"#).unwrap();
    for extension in ["rs", "ts", "js", "py", "go", "sh", "yaml", "json"] {
        for n in 0..20 {
            std::fs::write(root.join(format!("file{n}.{extension}")), "").unwrap();
        }
    }
    let config = config(&root);
    let (walk, calls, _) = measured(|| walk_applicable_area(&root, None, &config, None).unwrap());
    assert!(!walk.candidates.is_empty());
    assert_eq!(calls, vec![root], "only the walk root may need realpath");
}

#[test]
fn applicability_walk_concurrent_binds_share_one_scan() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::write(root.join("main.py"), "").unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let scans = std::sync::atomic::AtomicUsize::new(0);
    let start = std::sync::Barrier::new(3);
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..2 {
            workers.push(scope.spawn(|| {
                start.wait();
                cache
                    .walk(
                        &root,
                        &config,
                        Instant::now() + Duration::from_secs(10),
                        || {
                            scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Ok(scan(&root, &config))
                        },
                    )
                    .unwrap()
            }));
        }
        start.wait();
        let first = workers.remove(0).join().unwrap();
        let second = workers.remove(0).join().unwrap();
        assert_eq!(signature(&first), signature(&second));
    });
    assert_eq!(scans.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn applicability_walk_rechecks_ancestor_marker_without_watcher_event() {
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let root = parent.join("subdir");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("main.go"), "package main").unwrap();
    let config = config(&root);
    let before = walk_applicable_area(&root, None, &config, None).unwrap();
    assert!(!before
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));

    // This marker is outside the watched project, so no watcher event arrives.
    std::fs::write(parent.join("go.mod"), "module example.test/app\n").unwrap();
    let after = walk_applicable_area(&root, None, &config, None).unwrap();
    assert!(after
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));
    std::fs::remove_file(parent.join("go.mod")).unwrap();
    let removed = walk_applicable_area(&root, None, &config, None).unwrap();
    assert!(!removed
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));
}

#[test]
fn applicability_walk_equivalent_config_sets_share_one_scan() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let configs: Vec<_> = (0..8)
        .map(|rotation| {
            let mut config = config(&root);
            for offset in 0..16 {
                config
                    .disabled_lsp
                    .insert(format!("custom-{}", (offset + rotation) % 16));
            }
            config
        })
        .collect();
    let first = serde_json::to_vec(&configs[0]).unwrap();
    assert!(
        configs
            .iter()
            .skip(1)
            .any(|config| serde_json::to_vec(config).unwrap() != first),
        "fixture must exercise different HashSet serialization orders"
    );
    let cache = ApplicabilityCache::default();
    let mut scans = 0;
    for config in &configs {
        cache
            .walk(
                &root,
                config,
                Instant::now() + Duration::from_secs(5),
                || {
                    scans += 1;
                    Ok(scan(&root, config))
                },
            )
            .unwrap();
    }
    assert_eq!(scans, 1, "equivalent set values must share a cache entry");
}

#[test]
fn applicability_walk_keeps_ordered_server_arguments_in_key() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let mut first = config(&root);
    first.lsp_servers.push(crate::config::UserServerDef {
        id: "custom".into(),
        args: vec!["first".into(), "second".into()],
        ..Default::default()
    });
    let mut second = first.clone();
    second.lsp_servers[0].args.reverse();
    let cache = ApplicabilityCache::default();
    let mut scans = 0;
    for config in [&first, &second] {
        cache
            .walk(
                &root,
                config,
                Instant::now() + Duration::from_secs(5),
                || {
                    scans += 1;
                    Ok(scan(&root, config))
                },
            )
            .unwrap();
    }
    assert_eq!(scans, 2, "server argument order changes the snapshot");
}

/// The search for a server's root passes every folder above the project when it
/// finds no marker. Unrelated files come and go there all the time.
#[test]
fn applicability_walk_ignores_unrelated_entries_above_the_project() {
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let root = parent.join("project");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("main.go"), "package main").unwrap();
    let config = config(&root);
    walk_applicable_area(&root, None, &config, None).unwrap();
    let walks = applicability_metrics(&root).full_walks;
    filetime::set_file_mtime(&parent, filetime::FileTime::from_unix_time(1, 0)).unwrap();
    std::fs::create_dir(parent.join("another-project")).unwrap();
    walk_applicable_area(&root, None, &config, None).unwrap();
    assert_eq!(applicability_metrics(&root).full_walks, walks);
}

/// A session without a configured project root lets Rust's search leave the
/// walked folder, so a manifest or lock file above it selects the workspace.
#[test]
fn applicability_walk_notices_a_new_cargo_file_above_the_project() {
    for marker in ["Cargo.toml", "Cargo.lock"] {
        let temp = tempfile::tempdir().unwrap();
        let parent = crate::path_identity::canonicalize_normalized(temp.path());
        let root = parent.join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        let config = Config::default();
        let rust_root = || {
            walk_applicable_area(&root, None, &config, None)
                .unwrap()
                .candidates
                .iter()
                .find(|candidate| candidate.key.kind == ServerKind::Rust)
                .map(|candidate| candidate.key.root.clone())
        };
        assert_eq!(rust_root(), None, "{marker}");
        std::fs::write(
            parent.join(marker),
            "[workspace]\nmembers = [\"project\"]\n",
        )
        .unwrap();
        assert_eq!(rust_root().as_ref(), Some(&parent), "{marker}");
        std::fs::remove_file(parent.join(marker)).unwrap();
        assert_eq!(rust_root(), None, "{marker}");
    }
}

#[test]
fn applicability_walk_rechecks_a_folder_it_listed_above_the_project() {
    use crate::lsp::applicability_cache::{observe_listing, observe_path};
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let root = parent.join("project");
    let listed = parent.join("members");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&listed).unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let walks = std::cell::Cell::new(0);
    let walk = || {
        cache
            .walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(30),
                || {
                    walks.set(walks.get() + 1);
                    // A search may pass the folder before or after listing it.
                    observe_path(&listed);
                    observe_listing(&listed);
                    observe_path(&listed);
                    Ok(scan(&root, &config))
                },
            )
            .unwrap()
    };
    filetime::set_file_mtime(&listed, filetime::FileTime::from_unix_time(1, 0)).unwrap();
    walk();
    walk();
    assert_eq!(walks.get(), 1);
    std::fs::create_dir(listed.join("new")).unwrap();
    walk();
    assert_eq!(walks.get(), 2);
    // The same folder name can also come to mean another folder.
    std::fs::rename(&listed, parent.join("moved")).unwrap();
    std::fs::create_dir(&listed).unwrap();
    walk();
    assert_eq!(walks.get(), 3);
}

#[test]
fn applicability_walk_rechecks_ancestor_biome_contents_and_identity() {
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let root = parent.join("subdir");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("main.json"), "{}").unwrap();
    let marker = parent.join("biome.json");
    std::fs::write(&marker, r#"{"files":{"includes":["**"]}}"#).unwrap();
    let config = config(&root);
    let before = walk_applicable_area(&root, None, &config, None).unwrap();
    assert!(before
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Biome));

    // Preserve mtime across replacement: identity must still invalidate both
    // the walk result and the mtime-based Biome parse memo.
    let modified =
        filetime::FileTime::from_last_modification_time(&std::fs::metadata(&marker).unwrap());
    std::fs::rename(&marker, parent.join("old-biome.json")).unwrap();
    std::fs::write(&marker, r#"{"files":{"includes":["**","!**"]}}"#).unwrap();
    filetime::set_file_mtime(&marker, modified).unwrap();
    let after = walk_applicable_area(&root, None, &config, None).unwrap();
    assert!(!after
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Biome));
}

#[test]
fn applicability_walk_fifty_content_batches_do_zero_full_walks() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let source = root.join("main.py");
    std::fs::write(&source, "print(0)").unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let walk = || {
        cache
            .walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(10),
                || Ok(scan(&root, &config)),
            )
            .unwrap()
    };
    let before = signature(&walk());
    let baseline = cache.metrics(&root).full_walks;
    for n in 1..=50 {
        std::fs::write(&source, format!("print({n})")).unwrap();
        cache.invalidate_batch(
            &root,
            std::slice::from_ref(&source),
            crate::watcher_filter::watcher_event_is_content_only(&notify::EventKind::Modify(
                notify::event::ModifyKind::Data(notify::event::DataChange::Content),
            )),
        );
        assert_eq!(signature(&walk()), before);
    }
    let metrics = cache.metrics(&root);
    assert_eq!(
        metrics.full_walks - baseline,
        0,
        "content edits must not walk"
    );
    assert_eq!(metrics.hits, 50);
    assert_eq!(metrics.retained_content_batches, 50);
    assert_eq!(metrics.warm_validations, 50);
    assert!(metrics.invalidations.is_empty());
}

#[test]
fn applicability_walk_byte_budget_keeps_recently_used_snapshots() {
    // The product hands the cache and the walk roots in
    // `canonicalize_normalized` form (see `walk_applicable_area`); a bare
    // `fs::canonicalize` gives a verbatim `\\?\C:\...` root on Windows,
    // which no production caller passes.
    let warm = tempfile::tempdir().unwrap();
    let warm_root = crate::path_identity::canonicalize_normalized(warm.path());
    std::fs::write(warm_root.join("main.py"), "").unwrap();
    let warm_config = config(&warm_root);
    let other = tempfile::tempdir().unwrap();
    let other_root = crate::path_identity::canonicalize_normalized(other.path());
    // Each configuration is its own cache key for the same root.
    let other_config = |n: usize| {
        let mut config = config(&other_root);
        config.disabled_lsp.insert(format!("custom-{n}"));
        config
    };
    let cache = ApplicabilityCache::default();
    let walk = |root: &Path, config: &Config| {
        cache
            .walk(
                root,
                config,
                Instant::now() + Duration::from_secs(10),
                || Ok(scan(root, config)),
            )
            .unwrap();
    };
    walk(&warm_root, &warm_config);
    for n in 0..2 {
        walk(&other_root, &other_config(n));
    }
    let budget = cache.retained_bytes_for_test();
    cache.set_budget_for_test(budget);
    // At capacity, a lookup must still find its own warm snapshot.
    walk(&warm_root, &warm_config);
    // A new key at capacity makes room by dropping the least recently used
    // idle snapshot, not one a caller has just used.
    walk(&other_root, &other_config(2));
    assert_eq!(cache.retained_bytes_for_test(), budget);
    walk(&warm_root, &warm_config);
    let warm_metrics = cache.metrics(&warm_root);
    assert_eq!(
        warm_metrics.full_walks, 1,
        "a recently used snapshot must survive the cache cap: {warm_metrics:?}"
    );
    assert_eq!(warm_metrics.hits, 2);

    // The cap still bounds the cache: the oldest key was the one dropped,
    // and a key used since then is still warm.
    let other_walks = cache.metrics(&other_root).full_walks;
    walk(&other_root, &other_config(0));
    assert_eq!(cache.metrics(&other_root).full_walks, other_walks + 1);
    walk(&other_root, &other_config(2));
    assert_eq!(cache.metrics(&other_root).full_walks, other_walks + 1);
}

#[test]
fn applicability_walk_byte_budget_prefers_routes_but_still_evicts_bound_roots() {
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let a = parent.join("a");
    let b = parent.join("b");
    for root in [&a, &b] {
        std::fs::create_dir(root).unwrap();
        std::fs::write(root.join("main.py"), "print(1)\n").unwrap();
    }
    let cache = ApplicabilityCache::default();
    let walk = |root: &Path| {
        let config = config(root);
        cache
            .walk(
                root,
                &config,
                Instant::now() + Duration::from_secs(10),
                || Ok(scan(root, &config)),
            )
            .unwrap();
    };
    walk(&a);
    let a_bytes = cache.retained_bytes_for_test();
    walk(&b);
    let one_snapshot = a_bytes.max(cache.retained_bytes_for_test() - a_bytes);

    cache.add_bound_route_for_test(a.clone());
    cache.add_bound_route_for_test(a.clone());
    cache.remove_bound_route_for_test(&a);
    cache.set_budget_for_test(one_snapshot);
    assert_eq!(cache.retained_bytes_for_test(), a_bytes);
    cache.set_budget_for_test(usize::MAX);
    walk(&a);
    walk(&b);
    assert_eq!(cache.metrics(&a).hits, 1, "older bound root must survive");
    assert_eq!(
        cache.metrics(&b).full_walks,
        2,
        "newer unbound root must go first"
    );

    cache.add_bound_route_for_test(b.clone());
    cache.set_budget_for_test(one_snapshot);
    cache.set_budget_for_test(usize::MAX);
    walk(&b);
    walk(&a);
    assert_eq!(cache.metrics(&b).hits, 1);
    assert_eq!(cache.metrics(&a).full_walks, 2, "bound roots still use LRU");
}

#[test]
fn applicability_walk_config_change_keeps_active_content_cache() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let source = root.join("main.py");
    std::fs::write(&source, "print(0)").unwrap();
    let base_config = config(&root);
    let mut unused_config = base_config.clone();
    unused_config
        .disabled_lsp
        .insert("unused-server".to_owned());
    let mut active_config = base_config;
    active_config
        .disabled_lsp
        .insert("active-server".to_owned());
    let cache = ApplicabilityCache::default();
    let walk = |config: &Config| {
        cache
            .walk(
                &root,
                config,
                Instant::now() + Duration::from_secs(10),
                || Ok(scan(&root, config)),
            )
            .unwrap()
    };

    walk(&unused_config);
    walk(&active_config);
    let before_config_invalidation = cache.metrics(&root).full_walks;
    cache.invalidate(
        &root,
        crate::lsp::applicability_cache::InvalidationCause::SelectionInput,
    );
    walk(&active_config);
    let baseline = cache.metrics(&root).full_walks;
    assert_eq!(
        baseline,
        before_config_invalidation + 1,
        "the active config must rebuild"
    );

    for n in 1..=20 {
        std::fs::write(&source, format!("print({n})")).unwrap();
        cache.invalidate_batch(
            &root,
            std::slice::from_ref(&source),
            crate::watcher_filter::watcher_event_is_content_only(&notify::EventKind::Modify(
                notify::event::ModifyKind::Data(notify::event::DataChange::Content),
            )),
        );
        walk(&active_config);
    }

    let metrics = cache.metrics(&root);
    assert_eq!(
        metrics.full_walks - baseline,
        0,
        "content edits must not walk"
    );
    assert_eq!(metrics.retained_content_batches, 20);
    assert_eq!(metrics.warm_validations, 20);
}

struct WatcherWalkFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    config: Config,
    cache: ApplicabilityCache,
}

impl WatcherWalkFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("main.py"), "print(0)").unwrap();
        std::fs::write(root.join("go.mod"), "module example.test/app\n").unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join(".gitignore"), "# initial rules\n").unwrap();
        let mut config = config(&root);
        // Biome may probe ancestor directories outside this checkout. Other
        // parallel tempfile fixtures change those directories' metadata; this
        // fixture tests watcher invalidation, not ancestor revalidation.
        config.disabled_lsp.insert("biome".into());
        Self {
            _temp: temp,
            root,
            config,
            cache: ApplicabilityCache::default(),
        }
    }

    fn walk(&self) -> ApplicabilityWalk {
        self.cache
            .walk(
                &self.root,
                &self.config,
                Instant::now() + Duration::from_secs(10),
                || Ok(scan(&self.root, &self.config)),
            )
            .unwrap()
    }

    fn batch(&self, paths: &[PathBuf], kind: notify::EventKind) {
        self.cache.invalidate_batch(
            &self.root,
            paths,
            crate::watcher_filter::watcher_event_is_content_only(&kind),
        );
    }

    fn assert_one_new_walk(&self) -> ApplicabilityWalk {
        let result = self.walk();
        assert_eq!(self.cache.metrics(&self.root).full_walks, 2);
        result
    }
}

fn data_modify() -> notify::EventKind {
    notify::EventKind::Modify(notify::event::ModifyKind::Data(
        notify::event::DataChange::Content,
    ))
}

#[test]
fn applicability_walk_new_source_in_fresh_directory_invalidates() {
    let fixture = WatcherWalkFixture::new();
    assert!(!fixture
        .walk()
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));
    let source = fixture.root.join("fresh/deep/main.go");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, "package main").unwrap();
    fixture.batch(
        &[source],
        notify::EventKind::Create(notify::event::CreateKind::File),
    );
    assert!(fixture
        .assert_one_new_walk()
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));
    assert_eq!(
        fixture.cache.metrics(&fixture.root).invalidations["create_remove_rename_or_directory"],
        1
    );
}

#[test]
fn applicability_walk_deleted_source_invalidates() {
    let fixture = WatcherWalkFixture::new();
    assert!(!fixture.walk().candidates.is_empty());
    let source = fixture.root.join("main.py");
    std::fs::remove_file(&source).unwrap();
    fixture.batch(
        &[source],
        notify::EventKind::Remove(notify::event::RemoveKind::File),
    );
    assert!(!fixture
        .assert_one_new_walk()
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Python));
}

#[test]
fn applicability_walk_new_tsconfig_invalidates() {
    let fixture = WatcherWalkFixture::new();
    std::fs::write(fixture.root.join("main.ts"), "export const a = 1;").unwrap();
    fixture.walk();
    let config = fixture.root.join("tsconfig.json");
    std::fs::write(&config, "{}").unwrap();
    fixture.batch(
        &[config],
        notify::EventKind::Create(notify::event::CreateKind::File),
    );
    fixture.assert_one_new_walk();
}

#[test]
fn applicability_walk_package_json_content_invalidates() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();
    let manifest = fixture.root.join("package.json");
    std::fs::write(&manifest, r#"{"type":"module"}"#).unwrap();
    fixture.batch(&[manifest], data_modify());
    fixture.assert_one_new_walk();
    assert_eq!(
        fixture.cache.metrics(&fixture.root).invalidations["marker_ignore_config_or_ts_install"],
        1
    );
}

#[test]
fn applicability_walk_log_names_only_a_matched_trigger_path() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();
    let source = fixture.root.join("main.py");
    let marker = fixture.root.join("go.mod");
    fixture.batch(&[source.clone(), marker.clone()], data_modify());
    let (_, lines) = crate::logging::capture_log_lines(|| fixture.walk());
    let walks: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("LSP applicability full walk "))
        .collect();
    assert_eq!(walks.len(), 1, "{lines:?}");
    assert!(walks[0].contains(" cause=marker_ignore_config_or_ts_install "));
    assert!(
        walks[0].ends_with(&format!(
            " trigger_path={} trigger_path_candidates=2",
            serde_json::to_string(&marker.display().to_string()).unwrap(),
        )),
        "{}",
        walks[0]
    );

    // A directory batch cannot identify which subtree entry needs a walk.
    let directory = fixture.root.join("new directory");
    std::fs::create_dir(&directory).unwrap();
    fixture.batch(&[source, directory], notify::EventKind::Any);
    let (_, lines) = crate::logging::capture_log_lines(|| fixture.walk());
    let line = lines
        .iter()
        .find(|line| line.contains("LSP applicability full walk "))
        .unwrap();
    assert!(line.contains(" cause=create_remove_rename_or_directory "));
    assert!(
        line.ends_with(" trigger_path=null trigger_path_candidates=2"),
        "{line}"
    );

    fixture
        .cache
        .invalidate(&fixture.root, InvalidationCause::OverflowLostEvents);
    let (_, lines) = crate::logging::capture_log_lines(|| fixture.walk());
    let line = lines
        .iter()
        .find(|line| line.contains("LSP applicability full walk "))
        .unwrap();
    assert!(line.contains(" cause=overflow_or_lost_events "));
    assert!(
        line.ends_with(" trigger_path=null trigger_path_candidates=0"),
        "{line}"
    );
}

fn capture_applicability_walk_miss<T>(
    root: &Path,
    run: impl FnOnce() -> T,
    expected_reason: &str,
) -> (T, String, String) {
    let (result, lines) = crate::logging::capture_log_lines(run);
    let info_prefix = format!("INFO LSP applicability full walk root={} ", root.display());
    let mut infos = lines.iter().filter(|line| line.starts_with(&info_prefix));
    let info = infos.next().unwrap_or_else(|| panic!("{lines:?}"));
    assert!(
        info.contains(&format!(" miss_reason={expected_reason} ")),
        "{info}"
    );
    assert_eq!(infos.next(), None, "{lines:?}");
    let prefix = format!("DEBUG LSP applicability walk miss root={root:?} cause=");
    let mut walks = lines.iter().filter_map(|line| line.strip_prefix(&prefix));
    let line = walks.next().unwrap_or_else(|| panic!("{lines:?}"));
    assert_eq!(walks.next(), None, "{lines:?}");
    let (cause, work) = line.split_once(" entries=").unwrap();
    if let Some(watcher_reason) = cause.strip_prefix("watcher_event watcher_reason=") {
        assert!(
            info.contains(&format!(" cause={watcher_reason} ")),
            "{info}"
        );
    }
    if let Some(eviction) = cause.strip_prefix("evicted ") {
        assert!(
            info.contains(&format!(" miss_reason=evicted {eviction} ")),
            "{info}"
        );
    }
    let (entries, elapsed) = work.split_once(" elapsed_ms=").unwrap();
    assert!(elapsed.parse::<f64>().unwrap().is_finite());
    (result, cause.into(), entries.into())
}

#[test]
fn applicability_walk_reuses_snapshot_when_effective_grammar_storage_is_unchanged() {
    let mut fixture = WatcherWalkFixture::new();
    fixture.config.cache_dir = Some(fixture.root.join("cache"));
    let before = fixture.walk();

    let mut prepared = fixture.config.clone();
    prepared.storage_dir = Some(fixture.root.join("prepared-storage"));
    for epoch in 1..=5 {
        prepared.cache_epoch = epoch;
        let after = fixture
            .cache
            .walk(
                &fixture.root,
                &prepared,
                Instant::now() + Duration::from_secs(10),
                || Ok(scan(&fixture.root, &prepared)),
            )
            .unwrap();
        assert_eq!(canonical(&after), canonical(&before));
    }
    let metrics = fixture.cache.metrics(&fixture.root);
    assert_eq!(metrics.full_walks, 1);
    assert_eq!(metrics.misses, 1);
    assert_eq!(metrics.hits, 5);
}

#[test]
fn applicability_walk_names_checkout_config_and_watcher_causes() {
    let fixture = WatcherWalkFixture::new();
    let root = &fixture.root;
    let (first, cause, entries) =
        capture_applicability_walk_miss(root, || fixture.walk(), "first_walk");
    assert_eq!(cause, "new_checkout");
    assert_eq!(entries, first.entries().to_string());

    let (_, lines) = crate::logging::capture_log_lines(|| fixture.walk());
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("LSP applicability walk miss ")
                || line.contains("LSP applicability full walk ")),
        "{lines:?}"
    );

    let mut changed = fixture.config.clone();
    changed.disabled_lsp.insert("pyright".into());
    changed.experimental_lsp_ty = true;
    let (_, cause, _) = capture_applicability_walk_miss(
        root,
        || {
            fixture
                .cache
                .walk(
                    root,
                    &changed,
                    Instant::now() + Duration::from_secs(10),
                    || Ok(scan(root, &changed)),
                )
                .unwrap()
        },
        "config_key_changed",
    );
    assert_eq!(
        cause,
        "config_key_changed fields=disabled_lsp,experimental_lsp_ty"
    );

    fixture.batch(&[root.join("go.mod")], data_modify());
    let (_, cause, _) =
        capture_applicability_walk_miss(root, || fixture.walk(), "watcher_invalidated");
    assert_eq!(
        cause,
        "watcher_event watcher_reason=marker_ignore_config_or_ts_install"
    );
}

#[test]
fn owner_census_applicability_snapshot_charge_follows_eviction() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();
    let measured = &fixture.cache.owner_memory()[1];
    assert_eq!(measured.counts["completed_snapshots"], 1);
    let bytes = measured.counts["completed_snapshot_bytes"];
    assert!(bytes > 1);
    fixture.cache.set_budget_for_test(1);
    let evicted = &fixture.cache.owner_memory()[1];
    assert_eq!(evicted.counts["completed_snapshots"], 0);
    assert_eq!(evicted.counts["completed_snapshot_bytes"], 0);
}

#[test]
fn applicability_walk_distinguishes_eviction_from_config_change() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();

    let warm_bytes = fixture.cache.retained_bytes_for_test();
    let budget = warm_bytes - 1;
    fixture.cache.set_budget_for_test(budget);

    let (_, cause, _) =
        capture_applicability_walk_miss(&fixture.root, || fixture.walk(), "evicted");
    assert_eq!(
        cause,
        format!("evicted eviction_budget_bytes={budget} evicted_retained_bytes={warm_bytes}")
    );
    assert_eq!(fixture.cache.retained_bytes_for_test(), 0);
}

#[test]
fn applicability_walk_names_dependency_pruning_and_retry_causes() {
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let root = parent.join("checkout");
    std::fs::create_dir(&root).unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let walk = || cache.walk(&root, &config, deadline(), || Ok(scan(&root, &config)));
    walk().unwrap();

    std::fs::write(parent.join(".gitignore"), "# new ancestor input\n").unwrap();
    let (_, cause, _) =
        capture_applicability_walk_miss(&root, || walk().unwrap(), "dependency_validation");
    assert_eq!(cause, "dependency_validation");

    cache.invalidate(&root, InvalidationCause::OverflowLostEvents);
    cache.invalidate_batch(&root, &[root.join("missing.py")], false);
    let (_, cause, _) = capture_applicability_walk_miss(
        &root,
        || {
            cache
                .walk(&root, &config, deadline(), || {
                    Err(ApplicabilityResolutionError::RequestDeadline { root: root.clone() })
                })
                .unwrap_err()
        },
        "watcher_invalidated",
    );
    assert_eq!(
        cause,
        "watcher_event watcher_reason=overflow_or_lost_events"
    );

    let clock = Instant::now();
    let (_, cause, entries) = capture_applicability_walk_miss(
        &root,
        || {
            cache
                .walk_with_clock(
                    &root,
                    &config,
                    deadline(),
                    || clock,
                    || {
                        Err(ApplicabilityResolutionError::EntryLimitReached {
                            root: root.clone(),
                            entries: 5,
                        })
                    },
                )
                .unwrap_err()
        },
        "snapshot_not_reusable",
    );
    assert_eq!(cause, "snapshot_not_reusable");
    assert_eq!(entries, "5");

    let (_, cause, _) = capture_applicability_walk_miss(
        &root,
        || {
            cache
                .walk_with_clock(
                    &root,
                    &config,
                    deadline(),
                    || clock + Duration::from_secs(60),
                    || Ok(scan(&root, &config)),
                )
                .unwrap()
        },
        "incomplete_retry",
    );
    assert_eq!(cause, "incomplete_retry");
}

#[test]
fn applicability_walk_gitignore_content_invalidates() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();
    let ignore = fixture.root.join(".gitignore");
    std::fs::write(&ignore, "main.py\n").unwrap();
    fixture.batch(&[ignore], data_modify());
    let result = fixture.assert_one_new_walk();
    assert!(!result
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Python));
}

#[test]
fn applicability_walk_overflow_invalidates() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();
    fixture
        .cache
        .invalidate(&fixture.root, InvalidationCause::OverflowLostEvents);
    fixture.assert_one_new_walk();
    assert_eq!(
        fixture.cache.metrics(&fixture.root).invalidations["overflow_or_lost_events"],
        1
    );
}

#[test]
fn applicability_walk_rename_invalidates() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();
    let before = fixture.root.join("main.py");
    let after = fixture.root.join("renamed.py");
    std::fs::rename(&before, &after).unwrap();
    fixture.batch(
        &[before, after.clone()],
        notify::EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Both,
        )),
    );
    let result = fixture.assert_one_new_walk();
    assert!(result.candidates.iter().any(|c| c.source_file == after));
}

#[test]
fn applicability_walk_custom_marker_and_captured_ignore_content_invalidate() {
    let mut fixture = WatcherWalkFixture::new();
    fixture
        .config
        .lsp_servers
        .push(crate::config::UserServerDef {
            id: "custom".into(),
            root_markers: vec!["project.anchor".into()],
            ..Default::default()
        });
    let marker = fixture.root.join("project.anchor");
    let ignore = fixture.root.join(".ignore");
    std::fs::write(&marker, "before").unwrap();
    std::fs::write(&ignore, "# before").unwrap();
    fixture.walk();
    std::fs::write(&marker, "after").unwrap();
    fixture.batch(&[marker], data_modify());
    fixture.assert_one_new_walk();
    std::fs::write(&ignore, "# after").unwrap();
    fixture.batch(&[ignore], data_modify());
    fixture.walk();
    let metrics = fixture.cache.metrics(&fixture.root);
    assert_eq!(metrics.full_walks, 3);
    assert_eq!(
        metrics.invalidations["marker_ignore_config_or_ts_install"],
        2
    );
    assert!(metrics.dependency_count > 0);
}

/// The cache may be handed a root spelled differently from the normalized
/// paths its probes record: on Windows, `fs::canonicalize` returns a `\\?\`
/// verbatim path. Watcher paths built from that root must still be recognised
/// as selection inputs. A `..` component reproduces the mismatch everywhere.
#[test]
fn applicability_walk_selection_inputs_match_across_root_spellings() {
    let mut fixture = WatcherWalkFixture::new();
    std::fs::create_dir(fixture.root.join("nested")).unwrap();
    fixture.root = fixture.root.join("nested").join("..");
    let ignore = fixture.root.join(".ignore");
    std::fs::write(&ignore, "# before").unwrap();
    fixture.walk();
    std::fs::write(&ignore, "# after").unwrap();
    fixture.batch(&[ignore], data_modify());
    fixture.assert_one_new_walk();
    assert_eq!(
        fixture.cache.metrics(&fixture.root).invalidations["marker_ignore_config_or_ts_install"],
        1
    );
}

#[test]
fn applicability_walk_directory_event_invalidates() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();
    let path = fixture.root.join("folder");
    std::fs::create_dir(&path).unwrap();
    fixture.batch(&[path], data_modify());
    fixture.assert_one_new_walk();
}

/// A modify event with no more specific subtype is classified from disk: an existing
/// source file whose server is already selected cannot change the result,
/// whatever the event was.
#[test]
fn applicability_walk_ambiguous_modify_of_covered_source_keeps_result() {
    let fixture = WatcherWalkFixture::new();
    fixture.walk();
    fixture.batch(
        &[fixture.root.join("main.py")],
        notify::EventKind::Modify(notify::event::ModifyKind::Any),
    );
    let result = fixture.walk();
    let metrics = fixture.cache.metrics(&fixture.root);
    assert_eq!(metrics.full_walks, 1);
    assert_eq!(metrics.retained_topology_batches, 1);
    assert_eq!(
        canonical(&result),
        canonical(&scan(&fixture.root, &fixture.config))
    );
}

#[cfg(unix)]
#[test]
fn applicability_walk_symlinked_selection_input_content_invalidates() {
    let fixture = WatcherWalkFixture::new();
    let target = fixture.root.join("workspace.settings");
    std::fs::write(&target, "[workspace]\nmembers = []\n").unwrap();
    std::os::unix::fs::symlink(&target, fixture.root.join("Cargo.toml")).unwrap();
    std::fs::write(fixture.root.join("lib.rs"), "pub fn example() {}\n").unwrap();
    fixture.walk();
    std::fs::write(&target, "[workspace]\nmembers = []\nresolver = '2'\n").unwrap();
    // The watcher resolves the symlink, so its event names the target rather
    // than Cargo.toml. The captured input's identity must still invalidate it.
    fixture.batch(&[target], data_modify());
    fixture.assert_one_new_walk();
    assert_eq!(
        fixture.cache.metrics(&fixture.root).invalidations["marker_ignore_config_or_ts_install"],
        1
    );
}

#[cfg(unix)]
#[test]
fn applicability_walk_replaced_symlinked_input_target_invalidates() {
    let fixture = WatcherWalkFixture::new();
    let target = fixture.root.join("workspace.settings");
    std::fs::write(&target, "[workspace]\nmembers = []\n").unwrap();
    std::os::unix::fs::symlink(&target, fixture.root.join("Cargo.toml")).unwrap();
    std::fs::write(fixture.root.join("lib.rs"), "pub fn example() {}\n").unwrap();
    fixture.walk();
    // An atomic save writes a new file and renames it over the target, so
    // the target's identity changes and only its path can match the input.
    let staged = fixture.root.join("workspace.settings.new");
    std::fs::write(&staged, "[package]\nname = 'app'\nversion = '0.1.0'\n").unwrap();
    std::fs::rename(&staged, &target).unwrap();
    fixture.batch(
        &[staged, target],
        notify::EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Both,
        )),
    );
    fixture.assert_one_new_walk();
    assert_eq!(
        fixture.cache.metrics(&fixture.root).invalidations["marker_ignore_config_or_ts_install"],
        1
    );
}

#[test]
fn applicability_walk_running_burst_has_one_follow_up_that_sees_new_marker() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::write(root.join("main.go"), "package main").unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let scans = std::sync::atomic::AtomicUsize::new(0);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = std::sync::Mutex::new(release_rx);
    let (caller, waiter) = std::thread::scope(|scope| {
        let caller = scope.spawn(|| {
            cache.walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(5),
                || {
                    let attempt = scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let result = scan(&root, &config);
                    if attempt == 0 {
                        assert!(!result
                            .candidates
                            .iter()
                            .any(|c| c.key.kind == ServerKind::Go));
                        started_tx.send(()).unwrap();
                        release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(30))
                            .unwrap();
                    }
                    Ok(result)
                },
            )
        });
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let waiter = scope.spawn(|| {
            cache.walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(5),
                || {
                    scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(scan(&root, &config))
                },
            )
        });
        assert!(cache.wait_for_waiter_for_test(Instant::now() + Duration::from_secs(15)));
        std::fs::write(root.join("go.mod"), "module example.test/app\n").unwrap();
        for _ in 0..32 {
            cache.invalidate(&root, InvalidationCause::SelectionInput);
        }
        release_tx.send(()).unwrap();
        (
            caller.join().unwrap().unwrap(),
            waiter.join().unwrap().unwrap(),
        )
    });
    assert_eq!(scans.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(caller
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));
    assert_eq!(signature(&caller), signature(&waiter));
    assert_eq!(cache.metrics(&root).absorbed_triggers, 33);
    let next = cache
        .walk(
            &root,
            &config,
            Instant::now() + Duration::from_secs(5),
            || panic!("the follow-up must have cached the new marker"),
        )
        .unwrap();
    assert_eq!(scans.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(signature(&next), signature(&caller));

    std::fs::remove_file(root.join("go.mod")).unwrap();
    cache.invalidate(&root, InvalidationCause::SelectionInput);
    let after = cache
        .walk(
            &root,
            &config,
            Instant::now() + Duration::from_secs(5),
            || {
                scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(scan(&root, &config))
            },
        )
        .unwrap();
    assert_eq!(scans.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert!(!after
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));
}

#[test]
fn applicability_walk_cold_and_watcher_install_join_queued_in_both_orders() {
    for watcher_first in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        write_mixed_registry_fixture(&root);
        let config = mixed_registry_config(&root, true);
        let expected = canonical(&scan(&root, &config));
        let cache = ApplicabilityCache::default();
        cache.hold_queue_for_test();
        if watcher_first {
            cache.invalidate(&root, InvalidationCause::WatcherInstalled);
        }
        std::thread::scope(|scope| {
            let caller = scope.spawn(|| {
                cache
                    .walk(
                        &root,
                        &config,
                        Instant::now() + Duration::from_secs(10),
                        || Ok(scan(&root, &config)),
                    )
                    .unwrap()
            });
            assert!(cache.wait_for_queue_for_test(Instant::now() + Duration::from_secs(15)));
            if !watcher_first {
                cache.invalidate(&root, InvalidationCause::WatcherInstalled);
            }
            for _ in 0..32 {
                cache.invalidate(&root, InvalidationCause::SelectionInput);
            }
            cache.release_queue_for_test();
            assert_eq!(canonical(&caller.join().unwrap()), expected);
        });
        assert_eq!(cache.metrics(&root).full_walks, 1);
        assert_eq!(
            cache.metrics(&root).absorbed_triggers,
            if watcher_first { 33 } else { 34 }
        );
    }
}

#[test]
fn applicability_walk_watcher_install_during_cold_scan_requires_follow_up() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::write(root.join("main.go"), "package main").unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let mut scans = 0;
    let result = cache
        .walk(
            &root,
            &config,
            Instant::now() + Duration::from_secs(5),
            || {
                scans += 1;
                let walk = scan(&root, &config);
                if scans == 1 {
                    // The watcher gap includes a marker written after the walk read it.
                    std::fs::write(root.join("go.mod"), "module example.test/app\n").unwrap();
                    cache.invalidate(&root, InvalidationCause::WatcherInstalled);
                }
                Ok(walk)
            },
        )
        .unwrap();
    assert_eq!(scans, 2);
    assert!(result
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));
}

#[test]
fn applicability_walk_trigger_during_follow_up_is_not_lost() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::write(root.join("main.go"), "package main").unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let mut scans = 0;
    let result = cache
        .walk(
            &root,
            &config,
            Instant::now() + Duration::from_secs(5),
            || {
                scans += 1;
                let walk = scan(&root, &config);
                if scans == 1 {
                    std::fs::write(root.join("go.mod"), "module example.test/app\n").unwrap();
                    cache.invalidate(&root, InvalidationCause::SelectionInput);
                } else if scans == 2 {
                    std::fs::remove_file(root.join("go.mod")).unwrap();
                    cache.invalidate(&root, InvalidationCause::SelectionInput);
                }
                Ok(walk)
            },
        )
        .unwrap();
    assert_eq!(scans, 3);
    assert!(!result
        .candidates
        .iter()
        .any(|c| c.key.kind == ServerKind::Go));
}

#[test]
fn applicability_walk_panic_releases_flight_for_next_caller() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::write(root.join("main.py"), "").unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let scans = std::sync::atomic::AtomicUsize::new(0);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = std::sync::Mutex::new(release_rx);
    let recovered = std::thread::scope(|scope| {
        let caller = scope.spawn(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cache.walk(
                    &root,
                    &config,
                    Instant::now() + Duration::from_secs(5),
                    || {
                        scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        started_tx.send(()).unwrap();
                        release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(30))
                            .unwrap();
                        panic!("injected scan panic");
                    },
                )
            }))
        });
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let waiter = scope.spawn(|| {
            cache.walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(2),
                || {
                    scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(scan(&root, &config))
                },
            )
        });
        assert!(cache.wait_for_waiter_for_test(Instant::now() + Duration::from_secs(15)));
        release_tx.send(()).unwrap();
        assert!(caller.join().unwrap().is_err());
        waiter
            .join()
            .unwrap()
            .expect("panic must release the parked caller, not leave it waiting for its deadline")
    });
    let next = cache
        .walk(
            &root,
            &config,
            Instant::now() + Duration::from_secs(2),
            || panic!("the successful recovery scan should be cached"),
        )
        .unwrap();
    assert_eq!(signature(&next), signature(&recovered));
    assert_eq!(scans.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn applicability_walk_entry_budget_reports_incomplete() {
    let temp = tempfile::tempdir().unwrap();
    for n in 0..10 {
        std::fs::write(temp.path().join(format!("{n}.txt")), "").unwrap();
    }
    let error = walk_applicable_area_uncached(
        temp.path(),
        None,
        &config(temp.path()),
        Instant::now() + Duration::from_secs(10),
        3,
        RootPathMode::WalkEntry,
        false,
        &[],
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ApplicabilityResolutionError::EntryLimitReached { entries: 3, .. }
    ));
}

#[test]
fn applicability_walk_incomplete_backoff_reuses_failure_and_caps_retries() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    for n in 0..10 {
        std::fs::write(root.join(format!("{n}.txt")), "").unwrap();
    }
    let config = config(&root);
    let cache = super::super::applicability_cache::ApplicabilityCache::default();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut now = Instant::now();
    let mut expected_walks = 0;
    // Use a virtual retry clock so the full 30-second to 10-minute schedule is
    // checked without sleeps. Request deadlines still use the real clock.
    for seconds in [30, 60, 120, 240, 480, 600, 600] {
        let request = |now| {
            cache.walk_with_clock(
                &root,
                &config,
                deadline,
                || now,
                || {
                    walk_applicable_area_uncached(
                        &root,
                        None,
                        &config,
                        deadline,
                        3,
                        RootPathMode::WalkEntry,
                        false,
                        &[],
                    )
                },
            )
        };
        assert!(matches!(
            request(now),
            Err(ApplicabilityResolutionError::EntryLimitReached { entries: 3, .. })
        ));
        expected_walks += 1;
        for offset in [0, 1, seconds - 1] {
            assert!(matches!(
                request(now + Duration::from_secs(offset)),
                Err(ApplicabilityResolutionError::EntryLimitReached { entries: 3, .. })
            ));
        }
        assert_eq!(cache.metrics(&root).full_walks, expected_walks);
        now += Duration::from_secs(seconds);
    }
}

#[test]
fn applicability_walk_incomplete_watcher_churn_preserves_backoff_and_can_complete() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    for n in 0..10 {
        std::fs::write(root.join(format!("{n}.txt")), "").unwrap();
    }
    let config = config(&root);
    let cache = super::super::applicability_cache::ApplicabilityCache::default();
    let deadline = Instant::now() + Duration::from_secs(30);
    let start = Instant::now();
    let request = |now| {
        cache.walk_with_clock(
            &root,
            &config,
            deadline,
            || now,
            || {
                walk_applicable_area_uncached(
                    &root,
                    None,
                    &config,
                    deadline,
                    3,
                    RootPathMode::WalkEntry,
                    false,
                    &[],
                )
            },
        )
    };
    assert!(request(start).is_err());
    let changed = root.join("0.txt");
    std::fs::write(&changed, "changed").unwrap();
    assert!(cache
        .invalidate_batch(&root, std::slice::from_ref(&changed), true)
        .is_some());
    assert!(request(start + Duration::from_secs(1)).is_err());
    assert_eq!(cache.metrics(&root).full_walks, 1);

    // Repeated writes inside the same retry window must not restart discovery.
    for seconds in 2..22 {
        std::fs::write(&changed, format!("write {seconds}")).unwrap();
        assert!(cache
            .invalidate_batch(&root, std::slice::from_ref(&changed), true)
            .is_some());
        assert!(request(start + Duration::from_secs(seconds)).is_err());
        assert_eq!(cache.metrics(&root).full_walks, 1);
    }
    assert!(request(start + Duration::from_secs(29)).is_err());
    assert_eq!(cache.metrics(&root).full_walks, 1);
    assert!(request(start + Duration::from_secs(30)).is_err());
    assert_eq!(cache.metrics(&root).full_walks, 2);

    // A smaller area still waits for the doubled delay before it can complete.
    for n in 1..10 {
        std::fs::remove_file(root.join(format!("{n}.txt"))).unwrap();
    }
    assert!(cache
        .invalidate_batch(&root, &[root.join("1.txt")], false)
        .is_some());
    assert!(request(start + Duration::from_secs(31)).is_err());
    assert!(request(start + Duration::from_secs(89)).is_err());
    assert_eq!(cache.metrics(&root).full_walks, 2);
    let complete = request(start + Duration::from_secs(90)).unwrap();
    assert_eq!(complete.entries, 2); // The root directory and its remaining file.
    let cached = request(start + Duration::from_secs(3600)).unwrap();
    assert_eq!(signature(&cached), signature(&complete));
    assert_eq!(cache.metrics(&root).full_walks, 3);
    assert_eq!(cache.metrics(&root).hits, 1);

    // Completion clears the retry history: a newly oversized area starts at 30s.
    for n in 1..10 {
        std::fs::write(root.join(format!("{n}.txt")), "").unwrap();
    }
    cache.invalidate(
        &root,
        crate::lsp::applicability_cache::InvalidationCause::OverflowLostEvents,
    );
    let now = start + Duration::from_secs(3601);
    assert!(request(now).is_err());
    assert!(request(now + Duration::from_secs(29)).is_err());
    assert_eq!(cache.metrics(&root).full_walks, 4);
    assert!(request(now + Duration::from_secs(30)).is_err());
    assert_eq!(cache.metrics(&root).full_walks, 5);
}

#[test]
fn applicability_walk_incomplete_backoff_survives_invalidation_during_scan() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    for n in 0..10 {
        std::fs::write(root.join(format!("{n}.txt")), "").unwrap();
    }
    let config = config(&root);
    let cache = super::super::applicability_cache::ApplicabilityCache::default();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut now = Instant::now();
    for (index, seconds) in [30, 60].into_iter().enumerate() {
        assert!(cache
            .walk_with_clock(
                &root,
                &config,
                deadline,
                || now,
                || {
                    let result = walk_applicable_area_uncached(
                        &root,
                        None,
                        &config,
                        deadline,
                        3,
                        RootPathMode::WalkEntry,
                        false,
                        &[],
                    );
                    // Simulate an event arriving before the scan's result is stored.
                    cache.invalidate_batch(&root, &[root.join("0.txt")], true);
                    result
                }
            )
            .is_err());
        assert!(cache
            .walk_with_clock(
                &root,
                &config,
                deadline,
                || now + Duration::from_secs(seconds - 1),
                || panic!("an event during the failed scan must not bypass backoff")
            )
            .is_err());
        assert_eq!(cache.metrics(&root).full_walks, index as u64 + 1);
        now += Duration::from_secs(seconds);
    }
}

#[test]
fn applicability_walk_incomplete_backoff_does_not_cache_other_errors() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let config = config(&root);
    let cache = super::super::applicability_cache::ApplicabilityCache::default();
    for _ in 0..2 {
        assert!(cache
            .walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(30),
                || {
                    Err(ApplicabilityResolutionError::RootUnreadable {
                        root: root.clone(),
                        reason: "permission denied".into(),
                    })
                }
            )
            .is_err());
    }
    assert_eq!(cache.metrics(&root).full_walks, 2);
}

#[test]
fn applicability_walk_deadline_is_checked_inside_iterator() {
    let temp = tempfile::tempdir().unwrap();
    let result = walk_applicable_area_uncached(
        temp.path(),
        None,
        &config(temp.path()),
        Instant::now() - Duration::from_secs(1),
        200_000,
        RootPathMode::WalkEntry,
        false,
        &[],
    );
    assert!(matches!(
        result,
        Err(ApplicabilityResolutionError::RequestDeadline { .. })
    ));
}

#[cfg(unix)]
#[test]
fn applicability_walk_matches_legacy_nested_workspaces_and_outside_symlinks() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.join("crates/member/src")).unwrap();
    std::fs::create_dir_all(root.join("nested/src")).unwrap();
    std::fs::create_dir_all(root.join("python/deep")).unwrap();
    for (file, contents) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['crates/member']\nexclude = ['nested']\n",
        ),
        (
            "crates/member/Cargo.toml",
            "[package]\nname = 'member'\nversion = '0.1.0'",
        ),
        ("crates/member/src/lib.rs", ""),
        ("nested/Cargo.toml", "[workspace]\nmembers = []"),
        ("nested/src/lib.rs", ""),
        ("package.json", "{}"),
        ("main.ts", ""),
        ("python/pyproject.toml", "[tool.pyright]"),
        ("python/deep/requirements.txt", ""),
        ("python/deep/main.py", ""),
    ] {
        std::fs::write(root.join(file), contents).unwrap();
    }
    std::fs::write(outside.path().join("go.mod"), "module outside").unwrap();
    std::fs::write(outside.path().join("outside.go"), "").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("outside")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("outside.go"), root.join("outside.go")).unwrap();
    let config = config(&root);
    let old = legacy_walk(&root, &config);
    let new = scan(&root, &config);
    assert_eq!(signature(&old), signature(&new));
    assert!(new
        .candidates
        .iter()
        .any(|c| c.key.root == root && c.key.kind == ServerKind::Rust));
    assert!(!new.candidates.iter().any(|c| c.key.kind == ServerKind::Go));
}

// Frozen pre-optimization algorithm: keep the independent traversal and public
// root-resolution APIs so parity checks do not compare the fast path to itself.
fn legacy_walk(project_root: &Path, config: &Config) -> ApplicabilityWalk {
    legacy_scoped_walk(project_root, config, None)
}

fn legacy_scoped_walk(
    project_root: &Path,
    config: &Config,
    scopes: Option<&[PathBuf]>,
) -> ApplicabilityWalk {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    let mut markers = HashMap::new();
    let roots = scopes.unwrap_or_default();
    let mut builder =
        ignore::WalkBuilder::new(roots.first().map_or(project_root, PathBuf::as_path));
    for root in roots.iter().skip(1) {
        builder.add(root);
    }
    builder.same_file_system(true).standard_filters(true);
    let walker = crate::project_walk::apply_project_ignore_rules(
        &mut builder,
        project_root,
        if crate::data_layer::read_fence::active() {
            crate::project_walk::IgnoreFileAccess::Fenced
        } else {
            crate::project_walk::IgnoreFileAccess::Allowed
        },
    )
    .filter_entry(|entry| {
        !crate::lsp::roots::skip_in_server_walk(
            entry.file_name().to_string_lossy().as_ref(),
            entry.depth(),
        )
    })
    .build();
    for entry in walker {
        let entry = entry.unwrap();
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let file = entry.path();
        for definition in servers_with_root_marker(file, config) {
            if markers.contains_key(&definition.kind) {
                continue;
            }
            let directory = file.parent().unwrap_or(project_root).to_path_buf();
            let name = file.file_name().unwrap().to_string_lossy().into_owned();
            markers.insert(definition.kind.clone(), (definition, directory, name));
        }
        for definition in servers_for_file(file, config) {
            let Some(key) = server_key_for_definition(&definition, file, config) else {
                continue;
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            candidates.push(ApplicableServerCandidate {
                key,
                definition,
                source_file: file.into(),
            });
        }
    }
    ApplicabilityWalk {
        candidates,
        inspect_files: Default::default(),
        markers,
        entries: 0,
    }
}

fn write_mixed_registry_fixture(root: &Path) {
    for (name, contents) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers=['crates/member']\nexclude=['nested']",
        ),
        (
            "crates/member/Cargo.toml",
            "[package]\nname='member'\nversion='0.1.0'",
        ),
        ("crates/member/src/lib.rs", ""),
        ("nested/Cargo.toml", "[workspace]\nmembers=[]"),
        ("nested/src/lib.rs", ""),
        ("package.json", "{}"),
        (
            "biome.json",
            r#"{"files":{"includes":["**/*.ts","!**/skip.ts"]}}"#,
        ),
        ("src/keep.ts", ""),
        ("src/skip.ts", ""),
        ("src/data.json", "{}"),
        ("src/UPPER.TS", ""),
        ("next/package.json", "{}"),
        (
            "next/node_modules/typescript/package.json",
            r#"{"name":"typescript","version":"7.0.2"}"#,
        ),
        ("next/src/index.ts", ""),
        ("old/package.json", "{}"),
        (
            "old/node_modules/typescript/package.json",
            r#"{"name":"typescript","version":"5.9.3"}"#,
        ),
        ("old/src/index.ts", ""),
        ("python/pyproject.toml", "[tool.pyright]"),
        ("python/deep/requirements.txt", ""),
        ("python/deep/helper.py", ""),
        ("scripts/helper.py", ""),
        ("next/scripts/run.sh", ""),
        ("next/data.yaml", ""),
        ("custom/marker.root", ""),
        ("custom/main.xyz", ""),
        ("custom/other.XYZ", ""),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
}

fn mixed_registry_config(root: &Path, overrides: bool) -> Config {
    let mut config = config(root);
    config.experimental_lsp_ty = true;
    if overrides {
        use crate::config::UserServerDef;
        config.lsp_servers = vec![
            UserServerDef {
                id: "custom".into(),
                binary: "custom-lsp".into(),
                extensions: vec!["xyz".into(), "XYZ".into()],
                root_markers: vec!["marker.root".into()],
                ..Default::default()
            },
            UserServerDef {
                id: "typescript".into(),
                args: vec!["--stdio".into()],
                initialization_options: Some(
                    serde_json::json!({"preferences":{"quotePreference":"single"}}),
                ),
                ..Default::default()
            },
            UserServerDef {
                id: "biome".into(),
                root_markers: vec!["package.json".into()],
                ..Default::default()
            },
            UserServerDef {
                id: "go".into(),
                disabled: true,
                ..Default::default()
            },
        ];
    }
    config
}

#[test]
fn applicability_walk_mixed_registry_matches_legacy_byte_for_byte() {
    let temp = tempfile::tempdir().unwrap();
    // The uncached walk keeps its root's spelling, so hand it the normalized
    // root `walk_applicable_area` would. A bare `canonicalize` is `\\?\` on
    // Windows; the entry-level test below covers that spelling.
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    write_mixed_registry_fixture(&root);
    for overrides in [false, true] {
        let config = mixed_registry_config(&root, overrides);
        for scopes in [
            None,
            Some(vec![root.join("src/skip.ts")]),
            Some(vec![root.join("src/keep.ts")]),
            Some(vec![root.join("next"), root.join("custom")]),
        ] {
            let old = legacy_scoped_walk(&root, &config, scopes.as_deref());
            let new = walk_applicable_area_uncached(
                &root,
                scopes.as_deref(),
                &config,
                Instant::now() + Duration::from_secs(30),
                200_000,
                RootPathMode::WalkEntry,
                false,
                &[],
            )
            .unwrap();
            let candidates = |walk: ApplicabilityWalk| {
                walk.candidates
                    .into_iter()
                    .map(|c| (c.key, c.definition, c.source_file))
                    .collect::<Vec<_>>()
            };
            assert_eq!(new.markers, old.markers);
            assert_eq!(candidates(new), candidates(old));
        }
    }
}

/// Language servers are keyed and started by the roots the production entry
/// returns. Hand the entry the spelling a bare `fs::canonicalize` gives (`\\?\C:\...`
/// on Windows) and require the server keys legacy per-file resolution derives
/// from the same root, none of them verbatim. Source files and marker
/// directories keep each walk's own spelling, so only keys are compared.
#[test]
fn applicability_walk_entry_keys_match_legacy_for_canonicalized_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    write_mixed_registry_fixture(&root);
    for overrides in [false, true] {
        let config = mixed_registry_config(&root, overrides);
        for scopes in [None, Some(vec![root.join("next"), root.join("custom")])] {
            let old = legacy_scoped_walk(&root, &config, scopes.as_deref());
            let new = walk_applicable_area(
                &root,
                scopes.as_deref(),
                &config,
                Some(Instant::now() + Duration::from_secs(30)),
            )
            .unwrap();
            let keys = |walk: &ApplicabilityWalk| {
                walk.candidates
                    .iter()
                    .map(|c| (c.key.clone(), c.definition.clone()))
                    .collect::<Vec<_>>()
            };
            assert!(!new.candidates.is_empty());
            assert_eq!(keys(&new), keys(&old));
            for candidate in &new.candidates {
                assert!(
                    !is_windows_verbatim(&candidate.key.root),
                    "verbatim server root {}",
                    candidate.key.root.display()
                );
            }
        }
    }
}

fn cost_fixture(files_per_directory: usize, directories: usize) -> (tempfile::TempDir, Config) {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::write(root.join("package.json"), "{}").unwrap();
    std::fs::write(root.join("biome.json"), r#"{"files":{"includes":["**"]}}"#).unwrap();
    for directory in 0..directories {
        let dir = root.join(format!("packages/pkg{directory}/src"));
        std::fs::create_dir_all(&dir).unwrap();
        for file in 0..files_per_directory {
            let extension = ["ts", "json", "py", "sh", "yaml", "rs", "go", "txt"][file % 8];
            std::fs::write(dir.join(format!("file{file}.{extension}")), "").unwrap();
        }
    }
    let config = config(&root);
    (temp, config)
}

#[test]
fn applicability_walk_sibling_cost_does_not_rebuild_definitions_or_roots() {
    let (temp, config) = cost_fixture(512, 1);
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let (walk, allocations) = crate::test_allocations::count(|| scan(&root, &config));
    println!("sibling_files=512 allocations={allocations}");
    assert!(!walk.candidates.is_empty());
    assert!(
        allocations < 40_000,
        "per-file server discovery allocated {allocations} times"
    );
}

#[test]
#[ignore = "copies the repository for a before/after measurement"]
fn applicability_walk_repository_measurement() {
    let source = Path::new(crate::test_support::manifest_dir())
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let mut copied = 0;
    for entry in ignore::WalkBuilder::new(source).build() {
        let entry = entry.unwrap();
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let dest = root.join(entry.path().strip_prefix(source).unwrap());
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(entry.path(), dest).unwrap();
        copied += 1;
    }
    let config = config(&root);
    super::super::typescript_project::clear_typescript_selection();
    let (old, old_calls, old_time) = measured(|| legacy_walk(&root, &config));
    super::super::typescript_project::clear_typescript_selection();
    let (new, new_calls, new_time) =
        measured(|| walk_applicable_area(&root, None, &config, None).unwrap());
    let (_, cached_calls, cached_time) =
        measured(|| walk_applicable_area(&root, None, &config, None).unwrap());
    let metrics = applicability_metrics(&root);
    println!("copied_files={copied} visited_entries={} legacy: canonicalize={} elapsed={old_time:?}; lexical: canonicalize={} elapsed={new_time:?}; cached: canonicalize={} elapsed={cached_time:?}; full_walks={} cache_hits={}", new.entries(), old_calls.len(), new_calls.len(), cached_calls.len(), metrics.full_walks, metrics.hits);
    assert_eq!(signature(&old), signature(&new));
    assert_eq!(metrics.full_walks, 1, "the second lookup must not walk");
    assert_eq!(metrics.hits, 1);

    // Ignored build/install trees must not increase the iterator's entry count.
    for name in ["target", "node_modules"] {
        let dir = root.join(name).join("large-dependency/src");
        std::fs::create_dir_all(&dir).unwrap();
        for file in 0..1000 {
            std::fs::write(dir.join(format!("file{file}.rs")), "").unwrap();
        }
    }
    let ignored = scan(&root, &config);
    assert_eq!(ignored.entries(), new.entries());
    assert_eq!(signature(&ignored), signature(&new));
    println!(
        "ignored_added_files=2000 visited_entries={} extra_entries=0",
        ignored.entries()
    );
    assert_eq!(new_calls, vec![root]);
}

/// Mirror the TypeScript-selection half of `invalidate_applicability_batch`,
/// which these tests bypass to use their own cache.
fn forget_typescript_selection_for(paths: &[PathBuf]) {
    if paths.iter().any(|path| !path.is_file()) {
        super::super::typescript_project::clear_typescript_selection();
    } else {
        super::super::typescript_project::invalidate_typescript_selection(
            paths.iter().map(PathBuf::as_path),
        );
    }
}

/// Creating source files of languages the walk already selected, in
/// directories it visited, keeps the cached result without a walk. So does a
/// file in a hidden directory the walk never enters.
#[test]
fn applicability_walk_plain_source_creates_cause_no_full_walk() {
    let fixture = WatcherWalkFixture::new();
    std::fs::write(fixture.root.join("main.go"), "package main").unwrap();
    std::fs::create_dir(fixture.root.join("lib")).unwrap();
    std::fs::write(fixture.root.join("lib/util.py"), "").unwrap();
    std::fs::write(fixture.root.join("lib/util.go"), "package lib").unwrap();
    let before = fixture.walk();
    std::fs::create_dir(fixture.root.join(".cache")).unwrap();
    let create = notify::EventKind::Create(notify::event::CreateKind::File);
    for n in 0..20 {
        let paths = [
            fixture.root.join(format!("extra{n}.py")),
            fixture.root.join(format!("lib/extra{n}.go")),
            fixture.root.join(format!("notes{n}.txt")),
            // A shell script would select the Bash server, which no walked file
            // selects; the walk never enters the hidden directory.
            fixture.root.join(format!(".cache/scratch{n}.sh")),
        ];
        for path in &paths {
            std::fs::write(path, "").unwrap();
        }
        fixture.batch(&paths, create);
        assert_eq!(canonical(&fixture.walk()), canonical(&before), "batch {n}");
    }
    let metrics = fixture.cache.metrics(&fixture.root);
    assert_eq!(metrics.full_walks, 1, "plain source creates must not walk");
    assert_eq!(metrics.retained_topology_batches, 20);
    assert_eq!(
        canonical(&before),
        canonical(&scan(&fixture.root, &fixture.config))
    );
}

/// Deterministic xorshift generator, so a failing sequence can be replayed.
struct Sequence(u64);

impl Sequence {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
}

/// Random create, remove and rename batches over a mixed-language tree: after
/// every batch, the cached result (kept or walked again) must equal a fresh
/// walk of the tree.
#[test]
fn applicability_walk_incremental_batches_match_fresh_walks() {
    super::super::applicability_cache::SKIP_WALK_SETTLE.set(true);
    let mut retained = 0;
    let mut walks = 0;
    for seed in [
        0x9e37_79b9_7f4a_7c15,
        7,
        42,
        1234,
        0xdead_beef,
        31,
        99,
        2024,
        0x5eed,
        65_537,
        777,
        13,
        0xc0ffee,
        4096,
        123_456_789,
        8,
    ] {
        let (kept, walked) = differential_sequence(seed, 80);
        retained += kept;
        walks += walked;
    }
    // Both the kept and the walked paths must have run for the comparison to
    // cover the incremental decision.
    println!("kept={retained} walked={walks}");
    assert!(
        retained > 40,
        "only {retained} batches kept the cached result"
    );
    assert!(walks > 20, "only {walks} batches walked again");
}

fn differential_sequence(seed: u64, batches: usize) -> (u64, u64) {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::create_dir(root.join(".git")).unwrap();
    for (name, contents) in [
        (".gitignore", "ignored/\n"),
        ("Cargo.toml", "[workspace]\nmembers = ['crates/*']\n"),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = 'core'\nversion = '0.1.0'\n",
        ),
        ("crates/core/src/lib.rs", ""),
        ("go/go.mod", "module example.test/go\n"),
        ("go/main.go", "package main"),
        ("web/package.json", "{}"),
        ("web/src/index.ts", ""),
        ("web/src/app.js", ""),
        (
            "web/node_modules/typescript/package.json",
            r#"{"name":"typescript","version":"7.0.2"}"#,
        ),
        ("pkg/package.json", "{}"),
        ("py/pyproject.toml", "[project]\nname = 'py'\n"),
        ("py/app.py", ""),
        ("scripts/run.sh", ""),
        ("docs/readme.md", ""),
        ("ignored/skip.py", ""),
        ("node_modules/pkg/index.js", ""),
        (".cache/tmp.py", ""),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    let mut config = config(&root);
    // Biome probes directories above the checkout, which parallel tests change.
    config.disabled_lsp.insert("biome".into());
    let mut dirs: Vec<PathBuf> = [
        "",
        "crates/core/src",
        "go",
        "web/src",
        "pkg",
        "py",
        "scripts",
        "docs",
        "ignored",
        "node_modules/pkg",
        ".cache",
    ]
    .iter()
    .map(|dir| root.join(dir))
    .collect();
    let mut files: Vec<PathBuf> = [
        "crates/core/src/lib.rs",
        "go/main.go",
        "web/src/index.ts",
        "web/src/app.js",
        "py/app.py",
        "scripts/run.sh",
        "docs/readme.md",
        "ignored/skip.py",
        "node_modules/pkg/index.js",
        ".cache/tmp.py",
    ]
    .iter()
    .map(|file| root.join(file))
    .collect();
    let extensions = [
        "py", "go", "rs", "ts", "js", "sh", "yaml", "txt", "md", "c", "lua", "tmp",
    ];
    let markers = [
        (
            "Cargo.toml",
            "[package]\nname = 'extra'\nversion = '0.1.0'\n",
        ),
        ("go.mod", "module example.test/extra\n"),
        ("package.json", "{}"),
        ("pyproject.toml", "[project]\nname = 'extra'\n"),
    ];
    let cache = ApplicabilityCache::default();
    let walk = || {
        cache
            .walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(30),
                || Ok(scan(&root, &config)),
            )
            .unwrap()
    };
    walk();
    let mut sequence = Sequence(seed);
    let mut counter = 0;
    for batch in 0..batches {
        let mut paths = Vec::new();
        if batch == 0 {
            // Removing an installed TypeScript reported as its enclosing
            // `node_modules` alone: no recorded file or marker is below it,
            // but the walk read the install to choose the TypeScript server.
            let modules = root.join("web/node_modules");
            std::fs::remove_dir_all(&modules).unwrap();
            paths.push(modules);
        }
        let operations = if batch == 0 { 0 } else { 1 + sequence.below(3) };
        for _ in 0..operations {
            counter += 1;
            match sequence.below(100) {
                30..=34 => {
                    // Install or remove one package's TypeScript, reported as
                    // the topmost directory that appeared or disappeared.
                    let package = root.join(["", "web", "pkg"][sequence.below(3)]);
                    if !package.is_dir() {
                        continue;
                    }
                    let modules = package.join("node_modules");
                    if modules.exists() && sequence.below(2) == 0 {
                        std::fs::remove_dir_all(&modules).unwrap();
                        files.retain(|file| !file.starts_with(&modules));
                        dirs.retain(|dir| !dir.starts_with(&modules));
                        paths.push(modules);
                    } else {
                        let version = ["5.4.5", "5.9.3", "7.0.2"][sequence.below(3)];
                        let install = modules.join("typescript");
                        let reported = if modules.exists() {
                            install.clone()
                        } else {
                            modules
                        };
                        std::fs::create_dir_all(&install).unwrap();
                        std::fs::write(
                            install.join("package.json"),
                            format!(r#"{{"name":"typescript","version":"{version}"}}"#),
                        )
                        .unwrap();
                        paths.push(reported);
                    }
                }
                0..=29 => {
                    let dir = &dirs[sequence.below(dirs.len())];
                    let ext = extensions[sequence.below(extensions.len())];
                    let file = dir.join(format!("f{counter}.{ext}"));
                    std::fs::write(&file, "").unwrap();
                    paths.push(file.clone());
                    files.push(file);
                }
                35..=59 if !files.is_empty() => {
                    let file = files.swap_remove(sequence.below(files.len()));
                    std::fs::remove_file(&file).unwrap();
                    paths.push(file);
                }
                60..=74 if !files.is_empty() => {
                    let index = sequence.below(files.len());
                    let dir = &dirs[sequence.below(dirs.len())];
                    let ext = extensions[sequence.below(extensions.len())];
                    let to = dir.join(format!("f{counter}.{ext}"));
                    std::fs::rename(&files[index], &to).unwrap();
                    paths.push(std::mem::replace(&mut files[index], to.clone()));
                    paths.push(to);
                }
                75..=82 => {
                    let dir = &dirs[sequence.below(dirs.len())];
                    let (name, contents) = markers[sequence.below(markers.len())];
                    let marker = dir.join(name);
                    if !marker.exists() {
                        std::fs::write(&marker, contents).unwrap();
                        files.push(marker.clone());
                    }
                    paths.push(marker);
                }
                83..=94 => {
                    let parent = &dirs[sequence.below(dirs.len())];
                    let dir = parent.join(format!("d{counter}"));
                    std::fs::create_dir(&dir).unwrap();
                    // Some watchers report a new directory's files without the
                    // directory itself.
                    if sequence.below(2) == 0 {
                        paths.push(dir.clone());
                    }
                    if sequence.below(2) == 0 {
                        let ext = extensions[sequence.below(extensions.len())];
                        let file = dir.join(format!("f{counter}.{ext}"));
                        std::fs::write(&file, "").unwrap();
                        paths.push(file.clone());
                        files.push(file);
                    }
                    dirs.push(dir);
                }
                95..=97 if dirs.len() > 1 => {
                    let dir = dirs[1 + sequence.below(dirs.len() - 1)].clone();
                    let to = root.join(format!("r{counter}"));
                    std::fs::rename(&dir, &to).unwrap();
                    let moved = |path: &mut PathBuf| {
                        if let Ok(relative) = path.strip_prefix(&dir) {
                            *path = to.join(relative);
                        }
                    };
                    files.iter_mut().for_each(moved);
                    dirs.iter_mut().for_each(moved);
                    paths.push(dir);
                    paths.push(to);
                }
                98.. if dirs.len() > 1 => {
                    let dir = dirs[1 + sequence.below(dirs.len() - 1)].clone();
                    std::fs::remove_dir_all(&dir).unwrap();
                    // A recursive removal may be reported as the directory
                    // alone, or with the files it held.
                    let report_files = sequence.below(2) == 0;
                    files.retain(|file| {
                        let inside = file.starts_with(&dir);
                        if inside && report_files {
                            paths.push(file.clone());
                        }
                        !inside
                    });
                    dirs.retain(|other| !other.starts_with(&dir));
                    paths.push(dir);
                }
                _ => {}
            }
        }
        if paths.is_empty() {
            continue;
        }
        forget_typescript_selection_for(&paths);
        cache.invalidate_batch(&root, &paths, false);
        let cached = walk();
        let fresh = scan(&root, &config);
        assert_eq!(
            canonical(&cached),
            canonical(&fresh),
            "seed {seed} batch {batch} paths {paths:?}"
        );
    }
    let metrics = cache.metrics(&root);
    (metrics.retained_topology_batches, metrics.full_walks - 1)
}

#[cfg(unix)]
fn thread_cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid, writable timespec for the call to fill.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
        0
    );
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Replays 1,000 create and remove events on a 20,000-file tree, each
/// followed by a lookup as an inspection would make. "before" handles each
/// batch as the cache did before topology batches were checked, invalidating
/// the result; "after" uses the batch classification.
#[cfg(unix)]
#[test]
#[ignore = "builds a 20,000-file tree for a before/after measurement"]
fn applicability_walk_create_remove_burst_measurement() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    std::fs::write(root.join("go.mod"), "module example.test/app\n").unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname = 'app'\n").unwrap();
    let extensions = ["ts", "py", "rs", "go", "sh", "yaml", "txt", "md"];
    for directory in 0..200 {
        let dir = root.join(format!("packages/pkg{directory}/src"));
        std::fs::create_dir_all(&dir).unwrap();
        for file in 0..100 {
            let extension = extensions[file % extensions.len()];
            std::fs::write(dir.join(format!("file{file}.{extension}")), "").unwrap();
        }
    }
    let mut config = config(&root);
    config.disabled_lsp.insert("biome".into());
    for incremental in [false, true] {
        let cache = ApplicabilityCache::default();
        let walk = || {
            cache
                .walk(
                    &root,
                    &config,
                    Instant::now() + Duration::from_secs(60),
                    || Ok(scan(&root, &config)),
                )
                .unwrap()
        };
        walk();
        let walks_before = cache.metrics(&root).full_walks;
        let walk_micros_before = cache.metrics(&root).full_walk_micros;
        let cpu = thread_cpu_time();
        let wall = Instant::now();
        for n in 0..500 {
            let file = root.join(format!(
                "packages/pkg{}/src/burst{n}.{}",
                n % 200,
                extensions[n % extensions.len()]
            ));
            for create in [true, false] {
                if create {
                    std::fs::write(&file, "").unwrap();
                } else {
                    std::fs::remove_file(&file).unwrap();
                }
                let paths = std::slice::from_ref(&file);
                forget_typescript_selection_for(paths);
                if incremental {
                    cache.invalidate_batch(&root, paths, false);
                } else {
                    cache.invalidate(&root, InvalidationCause::CreateRemoveRename);
                }
                walk();
            }
        }
        let cpu = thread_cpu_time() - cpu;
        let metrics = cache.metrics(&root);
        println!(
            "{} events=1000 files=20000 full_walks={} cpu={cpu:?} wall={:?} full_walk_time={:?}",
            if incremental { "after" } else { "before" },
            metrics.full_walks - walks_before,
            wall.elapsed(),
            Duration::from_micros(metrics.full_walk_micros - walk_micros_before),
        );
        if incremental {
            assert_eq!(metrics.full_walks, walks_before);
        }
    }
}

/// Replays marker/ignore bursts through one worker with a replaceable pending
/// request, as background project refreshes do. Run the identical replay on
/// each revision; the counters exclude the initial cold walk.
#[test]
#[ignore = "before/after marker and ignore burst measurement"]
fn applicability_walk_marker_ignore_burst_measurement() {
    let (temp, config) = cost_fixture(20, 50);
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let cache = ApplicabilityCache::default();
    let walk = || {
        cache
            .walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(30),
                || Ok(scan(&root, &config)),
            )
            .unwrap()
    };
    walk();
    let before = cache.metrics(&root);
    let wall = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    let last = std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let mut last = None;
            while rx.recv().is_ok() {
                while rx.try_recv().is_ok() {}
                last = Some(walk());
            }
            last.unwrap()
        });
        for group in 0..16 {
            for event in 0..4 {
                let path = root.join(if event % 2 == 0 {
                    "go.mod"
                } else {
                    ".gitignore"
                });
                std::fs::write(
                    &path,
                    if event % 2 == 0 {
                        format!("module example.test/app{group}\n")
                    } else {
                        format!("# burst {group}/{event}\n")
                    },
                )
                .unwrap();
                cache.invalidate_batch(&root, &[path], true);
                tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        drop(tx);
        worker.join().unwrap()
    });
    let after = cache.metrics(&root);
    assert_eq!(canonical(&last), canonical(&scan(&root, &config)));
    println!(
        "marker_ignore_burst events=64 files=1000 full_walks={} full_walk_micros={} wall_micros={}",
        after.full_walks - before.full_walks,
        after.full_walk_micros - before.full_walk_micros,
        wall.elapsed().as_micros()
    );
}

/// A fresh walk counts every directory it enters as well as every file, and
/// reports an incomplete result past [`APPLICABILITY_WALK_ENTRY_LIMIT`]
/// entries. A covered file kept without a walk must count its new parent
/// directories too, even when the watcher reported only the file.
#[test]
fn applicability_walk_entry_estimate_counts_new_parent_directories_at_the_limit() {
    let fixture = WatcherWalkFixture::new();
    let real_entries = scan(&fixture.root, &fixture.config).entries;
    let create = notify::EventKind::Create(notify::event::CreateKind::File);
    for (walked_entries, file, walks_again) in [
        // One past the limit: a fresh walk reports an incomplete result.
        (
            APPLICABILITY_WALK_ENTRY_LIMIT - 2,
            "fresh/deeper/extra.py",
            true,
        ),
        (APPLICABILITY_WALK_ENTRY_LIMIT - 1, "fresh/extra.py", true),
        // Exactly at the limit: a fresh walk still completes.
        (
            APPLICABILITY_WALK_ENTRY_LIMIT - 3,
            "fresh/deeper/extra.py",
            false,
        ),
        (APPLICABILITY_WALK_ENTRY_LIMIT - 1, "extra.py", false),
    ] {
        let cache = ApplicabilityCache::default();
        // Pretend the tree already held all but a few entries of the limit.
        let walk = || {
            cache
                .walk(
                    &fixture.root,
                    &fixture.config,
                    Instant::now() + Duration::from_secs(10),
                    || {
                        let mut walk = scan(&fixture.root, &fixture.config);
                        walk.entries = walk.entries - real_entries + walked_entries;
                        Ok(walk)
                    },
                )
                .unwrap()
        };
        walk();
        let path = fixture.root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        let added = Path::new(file).components().count();
        assert_eq!(
            scan(&fixture.root, &fixture.config).entries,
            real_entries + added,
            "a fresh walk counts the file and each new directory"
        );
        cache.invalidate_batch(
            &fixture.root,
            std::slice::from_ref(&path),
            crate::watcher_filter::watcher_event_is_content_only(&create),
        );
        walk();
        assert_eq!(
            cache.metrics(&fixture.root).full_walks,
            1 + u64::from(walks_again),
            "{file} with {walked_entries} walked entries"
        );
        std::fs::remove_dir_all(fixture.root.join("fresh")).ok();
        std::fs::remove_file(fixture.root.join("extra.py")).ok();
    }
}

/// The root and a child package each install the same TypeScript, and only
/// the root has TypeScript sources, so the walk never reads the child's
/// install. The child's first TypeScript file shares the root's server and is
/// kept without a walk, but deciding that read the child's install. Removing
/// the child's `node_modules`, reported alone, must then walk again.
#[test]
fn applicability_walk_kept_create_records_the_inputs_it_read() {
    let mut fixture = WatcherWalkFixture::new();
    // Oxlint looks for its configuration above the checkout, in directories
    // parallel tests change; this test counts walks.
    fixture.config.disabled_lsp.insert("oxlint".into());
    let typescript = r#"{"name":"typescript","version":"5.4.5"}"#;
    for (name, contents) in [
        ("node_modules/typescript/package.json", typescript),
        ("src/index.ts", ""),
        ("pkg/package.json", "{}"),
        ("pkg/node_modules/typescript/package.json", typescript),
    ] {
        let path = fixture.root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    super::super::typescript_project::clear_typescript_selection();
    fixture.walk();
    let source = fixture.root.join("pkg/a.ts");
    std::fs::write(&source, "").unwrap();
    let created = [source];
    forget_typescript_selection_for(&created);
    fixture.batch(
        &created,
        notify::EventKind::Create(notify::event::CreateKind::File),
    );
    fixture.walk();
    assert_eq!(
        fixture.cache.metrics(&fixture.root).full_walks,
        1,
        "the child's file shares the root's TypeScript server: {:?}",
        fixture.cache.metrics(&fixture.root)
    );
    let modules = fixture.root.join("pkg/node_modules");
    std::fs::remove_dir_all(&modules).unwrap();
    let removed = [modules];
    forget_typescript_selection_for(&removed);
    fixture.batch(
        &removed,
        notify::EventKind::Remove(notify::event::RemoveKind::Folder),
    );
    let result = fixture.walk();
    assert_eq!(
        canonical(&result),
        canonical(&scan(&fixture.root, &fixture.config))
    );
    assert_eq!(
        fixture.cache.metrics(&fixture.root).full_walks,
        2,
        "removing an install the kept create read must walk again"
    );
}

#[test]
fn applicability_walk_rechecks_missing_external_shim_sdk_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let base = crate::path_identity::canonicalize_normalized(temp.path());
    let root = base.join("project");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    std::fs::write(root.join("index.ts"), "").unwrap();
    let shim = root.join("node_modules").join("typescript");
    std::fs::create_dir_all(&shim).unwrap();
    std::fs::write(
        shim.join("package.json"),
        r#"{"version":"6.0.2","dependencies":{"legacy":"npm:typescript"}}"#,
    )
    .unwrap();
    let mut config = config(&root);
    config
        .disabled_lsp
        .extend(["biome".into(), "oxlint".into()]);
    let cache = ApplicabilityCache::default();
    let walk = || {
        cache
            .walk(
                &root,
                &config,
                Instant::now() + Duration::from_secs(10),
                || Ok(scan(&root, &config)),
            )
            .unwrap()
    };
    walk();
    walk();
    assert_eq!(cache.metrics(&root).full_walks, 1);

    // Hoisted dependencies outside the watched project need stat rechecks,
    // including paths that did not exist during the first applicability scan.
    let sdk = base.join("node_modules").join("legacy");
    std::fs::create_dir_all(&sdk).unwrap();
    std::fs::write(sdk.join("package.json"), r#"{"version":"6.0.3"}"#).unwrap();
    walk();
    assert_eq!(cache.metrics(&root).full_walks, 2);
    std::fs::create_dir_all(sdk.join("lib")).unwrap();
    std::fs::write(sdk.join("lib").join("tsserver.js"), "").unwrap();
    walk();
    assert_eq!(cache.metrics(&root).full_walks, 3);
}

#[test]
fn releasing_a_root_frees_its_walks_and_keeps_bound_busy_and_other_roots() {
    const ROOTS: usize = 6;
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let cache = ApplicabilityCache::default();
    let deadline = || Instant::now() + Duration::from_secs(30);
    let roots = (0..ROOTS)
        .map(|index| {
            let root = parent.join(format!("root-{index}"));
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
            std::fs::write(root.join("lib.rs"), "fn f() {}\n").unwrap();
            root
        })
        .collect::<Vec<_>>();
    // Two configurations of one root have an entry each.
    let ty = |root: &Path| Config {
        experimental_lsp_ty: true,
        ..config(root)
    };
    let ask = |root: &Path, config: &Config| {
        signature(
            &cache
                .walk(root, config, deadline(), || Ok(scan(root, config)))
                .unwrap(),
        )
    };
    let before = roots
        .iter()
        .map(|root| (ask(root, &config(root)), ask(root, &ty(root))))
        .collect::<Vec<_>>();
    let flights = || cache.owner_memory()[1].counts["flights"];
    assert_eq!(flights(), 2 * ROOTS as u64);

    let (bound, rest) = roots.split_first().unwrap();
    let (busy, idle) = rest.split_first().unwrap();
    cache.add_bound_route_for_test(bound.clone());
    cache.release_root(bound);
    assert_eq!(flights(), 2 * ROOTS as u64, "a bound root was released");

    // A lookup in progress keeps its own entry until it ends, and only that one.
    cache.invalidate(busy, InvalidationCause::WatcherRemoved);
    cache
        .walk(busy, &config(busy), deadline(), || {
            cache.release_root(busy);
            assert_eq!(flights(), 2 * ROOTS as u64 - 1);
            Ok(scan(busy, &config(busy)))
        })
        .unwrap();
    assert_eq!(cache.retained_root_bytes(busy), 0);
    for root in idle {
        cache.release_root(root);
        assert_eq!(cache.retained_root_bytes(root), 0);
    }
    assert_eq!(flights(), 2);
    assert_eq!(
        cache.retained_bytes_for_test(),
        cache.retained_root_bytes(bound)
    );

    for (root, before) in roots.iter().zip(before) {
        assert_eq!((ask(root, &config(root)), ask(root, &ty(root))), before);
    }
    assert_eq!(flights(), 2 * ROOTS as u64);
}

/// A folder can be evicted while a lookup or a watcher check still uses its
/// walk. Nothing asks for the release again after that.
#[test]
fn a_walk_held_during_its_release_goes_with_its_last_holder_unless_bound_again() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    std::fs::write(root.join("lib.rs"), "fn f() {}\n").unwrap();
    let config = config(&root);
    let cache = ApplicabilityCache::default();
    let flights = || cache.owner_memory()[1].counts["flights"];
    let lookup = |during: &dyn Fn()| {
        let first = std::cell::Cell::new(true);
        let deadline = Instant::now() + Duration::from_secs(30);
        let walk = cache.walk(&root, &config, deadline, || {
            if first.replace(false) {
                during();
            }
            Ok(scan(&root, &config))
        });
        signature(&walk.unwrap())
    };

    let before = lookup(&|| {
        cache.release_root(&root);
        // A watcher check that starts and ends here is not the last holder.
        cache.invalidate(&root, InvalidationCause::CreateRemoveRename);
        assert_eq!(flights(), 1, "the lookup lost its entry");
    });
    assert_eq!(flights(), 0, "the released walk outlived its last holder");
    assert_eq!(cache.retained_bytes_for_test(), 0);

    let after = lookup(&|| {
        cache.release_root(&root);
        cache.add_bound_route_for_test(root.clone());
    });
    assert_eq!(after, before);
    assert_eq!(flights(), 1, "a folder that is bound again lost its walk");

    // The return voided the request, so a later lookup does not act on it.
    cache.remove_bound_route_for_test(&root);
    assert_eq!(lookup(&|| {}), before);
    assert_eq!(flights(), 1);
}
