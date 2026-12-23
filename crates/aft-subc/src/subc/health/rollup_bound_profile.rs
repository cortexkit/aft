//! Offline thread-CPU profile of the health rollup over folders with real,
//! bound index checkouts. Folders without a checkout skip the store reports,
//! the meaning-search survey and the memory figures, which are what a folder
//! costs on a running daemon.

use super::*;
use crate::test_allocations::profile::{cpu_ns, STEPS};
use aft_engine::test_bridge::display_data::meaning::fill_with_constant_vectors_for_test;
use aft_engine::test_bridge::display_data::memory_profile::{
    memory_figure_walks_for_test, memory_profile_layer_for_test, with_memory_walk_clock_for_test,
};

const FOLDERS: usize = 400;
const LARGE: usize = 5;
const TICK_MS: u64 = 3_000;
/// Two memory-census intervals, so every phase contains rollups that measure
/// the census and rollups that carry it.
const TICKS: u64 = 20;

struct Folder {
    root: ProjectRootId,
    ctx: Arc<AppContext>,
    edited: Vec<Vec<u8>>,
}

/// CPU of one kind of rollup, summed per step.
#[derive(Default)]
struct Samples {
    rollups: u64,
    cpu_ns: u64,
    slowest_ns: u64,
    walks: usize,
    steps: std::collections::BTreeMap<&'static str, u64>,
}

fn write_small_sources(root: &Path, index: usize) {
    let source = root.join("src");
    std::fs::create_dir_all(&source).unwrap();
    for file in 0..40 {
        std::fs::write(
            source.join(format!("file_{file}.rs")),
            format!(
                "pub fn folder_{index}_file_{file}() -> u32 {{ helper_{file}() }}\nfn helper_{file}() -> u32 {{ {file} }}\n"
            ),
        )
        .unwrap();
    }
}

fn bind(app: &Arc<App>, root: &ProjectRootId, storage: &Path) -> Arc<AppContext> {
    let mut config = crate::config::Config {
        project_root: Some(root.as_path().to_path_buf()),
        storage_dir: Some(storage.to_path_buf()),
        ..Default::default()
    };
    config.indexes.semantic = true;
    let ctx = Arc::new(AppContext::from_app(Arc::clone(app), config));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    let checkout = ctx.data_checkout().expect("bind checkout");
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(300)),
        aft_engine::data_layer::runtime::Fresh::Ready(_)
    ));
    checkout.wait_for_memory_profile_idle_for_test();
    checkout.configure_meaning(Some(&ctx.config().semantic));
    use aft_engine::data_layer::meaning::MeaningState;
    let deadline = Instant::now() + Duration::from_secs(300);
    while checkout.filling() || !matches!(checkout.meaning_status(), MeaningState::Serving { .. }) {
        assert!(Instant::now() < deadline, "meaning fill did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
    ctx
}

fn edit(folder: &Folder, path: &[u8], revision: &str) {
    use std::io::Write as _;
    let file = folder
        .root
        .as_path()
        .join(std::str::from_utf8(path).unwrap());
    writeln!(
        std::fs::OpenOptions::new().append(true).open(file).unwrap(),
        "\npub fn health_profile_{revision}() {{}}"
    )
    .unwrap();
}

#[test]
#[ignore = "manual health rollup CPU profile over 400 bound folders; use --profile ci-storm"]
fn profile_rollup_over_bound_folders() {
    assert!(!cfg!(debug_assertions), "use --profile ci-storm");
    let dirs = tempfile::tempdir().unwrap();
    let storage = dirs.path().join("storage");
    std::fs::create_dir(&storage).unwrap();
    let source = crate::test_support::manifest_dir().join("../..");
    let app = crate::test_app();
    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        actor_cap: FOLDERS + 8,
        ..Default::default()
    });
    // Retain every engine: an evicted one would hide the memory walk's cost.
    memory_profile_layer_for_test().set_engine_budget(8 << 30);
    memory_profile_layer_for_test().set_engine_idle(Duration::from_secs(3600));

    let mut fills = Vec::new();
    let mut folders = Vec::new();
    for index in 0..FOLDERS {
        let path = dirs.path().join(format!("folder-{index:03}"));
        std::fs::create_dir(&path).unwrap();
        if index < LARGE {
            // One folder is the size of a real repository; its walk is the
            // longest single piece of a rollup.
            memory_engine_profile::copy_sources_matching(&source, &path, |path| {
                index == 0
                    || path.starts_with("crates/aft-index")
                    || path.starts_with("crates/aft-tools")
            });
        } else {
            write_small_sources(&path, index);
        }
        let root = ProjectRootId::from_path(&path).unwrap();
        fills.push(fill_with_constant_vectors_for_test(root.as_path(), 2));
        let ctx = bind(&app, &root, &storage);
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let mut folder = Folder {
            root,
            ctx,
            edited: Vec::new(),
        };
        if index < LARGE {
            let checkout = folder.ctx.data_checkout().unwrap();
            folder.edited = checkout
                .checkout()
                .view()
                .unwrap()
                .state()
                .paths()
                .iter()
                .filter(|entry| {
                    entry.path.starts_with(b"crates/aft-tools/src/") && entry.path.ends_with(b".rs")
                })
                .take(40)
                .map(|entry| entry.path.to_vec())
                .collect();
            for path in &folder.edited {
                edit(&folder, path, &format!("seed_{index}"));
            }
            checkout.checkout().record_paths(&folder.edited).unwrap();
            checkout.checkout().refresh_callgraph().unwrap();
            checkout.wait_for_memory_profile_idle_for_test();
            let mut seen = aft_store::heap::Seen::counting_map_set_entries();
            STEPS.with(|steps| *steps.borrow_mut() = Some(Default::default()));
            let started = cpu_ns();
            checkout.checkout().memory(&mut seen);
            let spent = cpu_ns() - started;
            println!(
                "bound-walk folder={index} paths={} cpu_ms={:.2} map_set_entries={} engine={:?}",
                checkout.view().unwrap().state().paths().len(),
                spent as f64 / 1e6,
                seen.map_set_entries_visited(),
                checkout.checkout().engine_memory_parts()
            );
            for (step, (cpu, _, _)) in STEPS.with(|steps| steps.borrow_mut().take()).unwrap() {
                println!("bound-walk   {:>8.3} ms  {step}", cpu as f64 / 1e6);
            }
        }
        if index % 50 == 49 {
            println!("bound {} folders", index + 1);
        }
        folders.push(folder);
    }

    let epoch = Instant::now();
    let mut elapsed = Duration::ZERO;
    for (label, count, busy) in [
        ("idle", 100, false),
        ("idle", 400, false),
        ("5 busy", 100, true),
        ("5 busy", 400, true),
    ] {
        let cache = HealthRollupCache::new();
        let actors = folders[..count]
            .iter()
            .map(|folder| (folder.root.clone(), Arc::clone(&folder.ctx)))
            .collect::<Vec<_>>();
        let mut carried = Samples::default();
        let mut measured = Samples::default();
        for tick in 0..=TICKS {
            if busy && tick > 0 {
                for folder in &folders[..LARGE] {
                    let path = &folder.edited[0];
                    edit(folder, path, &format!("{count}_{tick}"));
                    let checkout = folder.ctx.data_checkout().unwrap();
                    checkout
                        .checkout()
                        .record_paths(std::slice::from_ref(path))
                        .unwrap();
                    checkout.checkout().refresh_callgraph().unwrap();
                }
            }
            elapsed += Duration::from_millis(TICK_MS);
            cache.clock_ms.store(tick * TICK_MS, Ordering::Relaxed);
            let censuses = cache.census_builds_for_test();
            let walks = memory_figure_walks_for_test();
            STEPS.with(|steps| *steps.borrow_mut() = Some(Default::default()));
            let started = cpu_ns();
            with_memory_walk_clock_for_test(epoch + elapsed, || {
                cache.publish(Some(build_health_diagnostic_rollup_from_actors(
                    &cache,
                    &executor,
                    &app,
                    actors.clone(),
                )));
            });
            let spent = cpu_ns() - started;
            let steps = STEPS.with(|steps| steps.borrow_mut().take()).unwrap();
            if tick == 0 {
                // The first rollup measures everything once.
                println!(
                    "bound-rollup folders={count} {label} first cpu_ms={:.2}",
                    spent as f64 / 1e6
                );
                continue;
            }
            let samples = if cache.census_builds_for_test() > censuses {
                &mut measured
            } else {
                &mut carried
            };
            samples.rollups += 1;
            samples.cpu_ns += spent;
            samples.slowest_ns = samples.slowest_ns.max(spent);
            samples.walks += memory_figure_walks_for_test() - walks;
            for (step, (cpu, _, _)) in steps {
                *samples.steps.entry(step).or_default() += cpu;
            }
        }
        let snapshot = cache.published_snapshot();
        assert_eq!(snapshot.metrics["actor_count"], count);
        println!(
            "bound-rollup folders={count} {label} cpu_ms_per_minute={:.1}",
            (carried.cpu_ns + measured.cpu_ns) as f64 / 1e6 * (60_000 / (TICKS * TICK_MS)) as f64
        );
        for (kind, samples) in [("carried census", carried), ("measured census", measured)] {
            let per_rollup = |ns: u64| ns as f64 / 1e6 / samples.rollups.max(1) as f64;
            println!(
                "bound-rollup folders={count} {label} {kind}: rollups={} cpu_ms_per_rollup={:.2} slowest_ms={:.2} checkout_walks={}",
                samples.rollups,
                per_rollup(samples.cpu_ns),
                samples.slowest_ns as f64 / 1e6,
                samples.walks,
            );
            let mut steps = samples.steps.iter().collect::<Vec<_>>();
            steps.sort_by(|left, right| right.1.cmp(left.1));
            for (step, cpu) in steps.into_iter().take(16) {
                println!("bound-step   {:>8.3} ms  {step}", per_rollup(*cpu));
            }
        }
    }
}
