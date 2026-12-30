//! Measures an unpublished update from one AFT revision to another. See the
//! test for the revision environment variables. Run this test in isolation.

use super::super::refresh_cost_measure::timed;
use super::*;
use crate::data_layer::dead_code_graph::{CallGraphFiles, DeadCodeGraph, SeedClass};
use crate::data_layer::meaning::Meaning;
use crate::data_layer::refresh_budget::RECORD;
use rayon::prelude::*;

struct NoEntryPoints;

impl crate::data_layer::dead_code_snapshot::EntryPoints for NoEntryPoints {
    fn resolve(&self, _: &Path, _: &[PathBuf]) -> BTreeSet<PathBuf> {
        BTreeSet::new()
    }
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let result = std::process::Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "git {args:?}: {result:?}");
    result.stdout
}

fn sample(checkout: &Checkout, meaning: &Meaning, label: &str) {
    use aft_store::heap::{HeapBytes, Seen};
    let memory = checkout.memory(&mut aft_store::heap::Seen::new());
    eprintln!("MEASURE {label}: {memory:?}");
    eprintln!("MEASURE {label}: {:?}", checkout.callgraph_memory_parts());
    eprintln!(
        "MEASURE {label}: meaning_bytes={:?}",
        meaning.memory(&mut aft_store::heap::Seen::new())
    );
    let live = checkout.live.read().unwrap();
    if let Some(refreshed) = &live.refreshed {
        // The map's entries also cost space, so its total is a little more
        // than the owned resolutions and fragment terms below.
        let seen = &mut Seen::new();
        let resolutions = refreshed
            .replaced
            .values()
            .map(|file| file.resolution.heap_bytes(seen))
            .sum::<usize>();
        let prepared = refreshed
            .replaced
            .values()
            .map(|file| file.filed.heap_bytes(seen))
            .sum::<usize>();
        eprintln!("MEASURE {label}: encoded_resolutions_bytes={resolutions} prepared_fragment_terms_bytes={prepared}");
    }
}

fn broad_refresh(checkout: &Checkout) -> UpdateStats {
    // Measure the incremental path even if a busy checkout of this size
    // would normally switch to a cold build before reaching it.
    *RECORD.lock().unwrap() = Some(Vec::new());
    let guard = RefreshMemory::simulated(u64::MAX, |_, _| None);
    let result = checkout.refresh_callgraph_with(&guard);
    let _ = RECORD.lock().unwrap().take();
    let stats = result.unwrap().unwrap();
    assert!(!stats.cold_build);
    stats
}

fn input_cost(checkout: &Checkout) {
    let changes = checkout.live.read().unwrap().changes.clone();
    let work = changes
        .iter()
        .filter_map(|(path, change)| {
            let member = change.record.as_ref()?;
            let extracted @ Extracted::Parse(..) = change.content.get() else {
                return None;
            };
            let bytes =
                std::fs::read(checkout.root().join(std::str::from_utf8(path).unwrap())).unwrap();
            Some((
                extracted,
                RecordedSource {
                    path: path.clone(),
                    language: member.language.to_string(),
                    content: member.content,
                    bytes,
                },
            ))
        })
        .collect::<Vec<_>>();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(8)
        .build()
        .unwrap();
    let (_, decode) = timed(|| {
        pool.install(|| {
            work.par_iter().for_each(|(extracted, _)| {
                assert!(matches!(
                    extracted.decode_input().unwrap(),
                    ChangeInput::Parse(_)
                ));
            });
        })
    });
    let (_, parse) = timed(|| {
        pool.install(|| {
            let absent = StoredRecords::default();
            work.par_iter().for_each(|(_, source)| {
                assert!(matches!(
                    extract_recorded(source, &absent).1,
                    ChangeInput::Parse(_)
                ));
            });
        })
    });
    eprintln!(
        "MEASURE input only, files={}: decode {decode}; parse and encode {parse}",
        work.len()
    );
}

#[test]
#[ignore = "measures two large AFT updates and resident-memory peaks"]
fn measure_pending_changed_parses() {
    let repo = std::env::var("AFT_PENDING_REPO").unwrap();
    let old = std::env::var("AFT_PENDING_OLD").unwrap();
    let new = std::env::var("AFT_PENDING_NEW").unwrap();
    let work = tempfile::tempdir().unwrap();
    git(work.path(), &["clone", "-qs", "--", &repo, "files"]);
    let root = work.path().join("files");
    git(&root, &["checkout", "-q", "--detach", &old]);
    let district = root.join("pending_measure_edit.rs");
    std::fs::write(&district, "pub fn pending_measure_edit() -> usize { 0 }\n").unwrap();
    let layer = Arc::new(DataLayer::new(64 << 20, 8));
    layer.set_engine_idle(std::time::Duration::from_secs(3600));
    let family = FamilyId::from_digest(Digest128::of(b"pending measure"));
    let store = work.path().join("store");
    let checkout = Checkout::bind(layer, &store, family, &root).unwrap();
    let meaning = Meaning::new(&store);
    eprintln!("MEASURE building {old}");
    checkout.build().unwrap();
    checkout.clear_engine_for_build();
    sample(&checkout, &meaning, "clean, no engine");

    // Use real changed files from the two revisions. Take modified Rust files
    // only, so deletions and edits to unrelated fixture data do not reduce the
    // count of files that have a parse to retain or to decode again.
    let diff = git(
        &root,
        &[
            "diff",
            "--no-renames",
            "--diff-filter=M",
            "--name-only",
            "-z",
            &old,
            &new,
            "--",
            "crates/*.rs",
        ],
    );
    let mut paths = diff
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect::<Vec<_>>();
    paths.truncate(1500);
    assert_eq!(paths.len(), 1500);
    let mut args = vec!["checkout", "-q", &new, "--"];
    args.extend(paths.iter().map(|path| std::str::from_utf8(path).unwrap()));
    git(&root, &args);
    checkout.record_paths(&paths).unwrap();
    sample(&checkout, &meaning, "recorded, no engine");
    let (todos, time) = timed(|| {
        checkout
            .todo_counts(&checkout.view().unwrap(), &paths, 1 << 20)
            .unwrap()
    });
    eprintln!("MEASURE TODO count: {time}, files={}", todos.len());
    drop(todos);
    sample(&checkout, &meaning, "counted TODOs, no engine");

    let (first, time) = timed(|| broad_refresh(&checkout));
    eprintln!(
        "MEASURE first broad refresh: {time}, files={}",
        first.changed_paths
    );
    checkout.clear_engine_for_build();
    sample(&checkout, &meaning, "refreshed and released");
    // Build the snapshot once, then ask for the same answer again using the
    // served view, not an engine.
    let view = checkout.view().unwrap();
    for label in ["first", "second"] {
        let (snapshot, time) = timed(|| view.dead_code_snapshot_shared(&NoEntryPoints));
        eprintln!(
            "MEASURE {label} dead code: {time}, files={}",
            snapshot.unwrap().files.len()
        );
    }
    let files = view.dead_code_files();
    let (projected, time) = timed(|| {
        let graph = DeadCodeGraph::open_lazy(&root, &files);
        graph.compact_targets(true);
        paths
            .iter()
            .map(|path| std::str::from_utf8(path).unwrap())
            .filter(|path| files.has_file(path))
            .map(|path| {
                graph
                    .project_file(path, &|_| SeedClass::Production, false)
                    .unwrap()
                    .outbound_calls
                    .len()
            })
            .sum::<usize>()
    });
    eprintln!("MEASURE changed dead-code file projections: {time}, outbound_calls={projected}");
    drop(view);
    let (retry, time) = timed(|| broad_refresh(&checkout));
    eprintln!(
        "MEASURE repeated broad refresh: {time}, files={}",
        retry.changed_paths
    );
    input_cost(&checkout);
    checkout.publish_changes().unwrap().unwrap();

    let mut laps = Vec::new();
    for edit in 1..=31 {
        let source = format!("pub fn pending_measure_edit() -> usize {{ {edit} }}\n");
        std::fs::write(&district, source).unwrap();
        checkout
            .record_paths(&[b"pending_measure_edit.rs".to_vec()])
            .unwrap();
        let start = Instant::now();
        let stats = checkout.refresh_callgraph().unwrap().unwrap();
        laps.push(start.elapsed().as_micros());
        assert_eq!(stats.changed_paths, 1);
        assert!(!stats.cold_build);
    }
    laps.sort_unstable();
    eprintln!(
        "MEASURE single edit with resident engine: median_us={} p90_us={}",
        laps[15], laps[27]
    );
}
