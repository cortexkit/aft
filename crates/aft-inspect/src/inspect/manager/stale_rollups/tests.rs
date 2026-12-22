use super::*;
use crate::config::Config;
use crate::inspect::oxc_engine::ANALYZE_FILE_FACTS_CALLS;
use crate::inspect::scanners::unused_exports::run_unused_exports_scan_with_oxc;
use crate::parser::SymbolCache;
use std::fs;
use std::sync::RwLock;

mod current_results;
mod other_categories;

const CATEGORY: InspectCategory = InspectCategory::UnusedExports;
const ALIASES: &str =
    r#"{"compilerOptions":{"baseUrl":".","paths":{"@right/*":["packages/right/*"]}}}"#;

struct Fixture {
    _dir: tempfile::TempDir,
    cache: InspectCache,
    snapshot: InspectSnapshot,
    scopes: Vec<JobScope>,
}

impl Fixture {
    fn new(pairs: usize, remove_generated_hints: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = super::super::super::job::canonicalize_normalized(dir.path());
        let left = root.join("packages/left");
        let right = root.join("packages/right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        fs::write(root.join("package.json"), r#"{"private":true}"#).unwrap();
        fs::write(root.join("tsconfig.json"), r#"{"extends":"./base.json"}"#).unwrap();
        fs::write(root.join("base.json"), ALIASES).unwrap();
        let mut files = Vec::new();
        for i in 0..pairs {
            let importer = left.join(format!("file-{i}.ts"));
            let exporter = right.join(format!("file-{i}.ts"));
            fs::write(
                &importer,
                format!("import {{ used }} from '@right/file-{i}';\nexport const left = used();\n"),
            )
            .unwrap();
            fs::write(
                &exporter,
                "export function used() { return 1; }\nexport const right = 2;\n",
            )
            .unwrap();
            files.extend([importer, exporter]);
        }
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-cache/inspect"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let mut job =
            scoped_tier2_rollup_job(None, &snapshot, CATEGORY, &JobScope::for_project(&root))
                .unwrap();
        job.scope_files = files.clone();
        let oxc =
            crate::inspect::oxc_engine::analyze_files(&root, &files, AnalyzeOptions::default())
                .unwrap();
        let mut scan = run_unused_exports_scan_with_oxc(&job, Some(&oxc))
            .outcome
            .unwrap();
        assert_eq!(scan.contributions.len(), 2 * pairs);
        if remove_generated_hints {
            for record in &mut scan.contributions {
                record
                    .contribution
                    .as_object_mut()
                    .unwrap()
                    .remove("generated");
            }
        }
        let cache = InspectCache::open(snapshot.inspect_dir.clone(), root.clone()).unwrap();
        cache
            .store_tier2_result(job.key, &files, &scan.contributions, scan.aggregate)
            .unwrap();
        let scopes = [
            vec![left],
            vec![right.clone()],
            vec![right.join("file-0.ts")],
            vec![root.join("empty")],
        ]
        .into_iter()
        .map(|paths| JobScope::from_roots(&root, paths))
        .collect();
        Self {
            _dir: dir,
            cache,
            snapshot,
            scopes,
        }
    }

    fn call(&self, manager: &InspectManager, scope: &JobScope, time: u64) -> Value {
        manager.tier2_incomplete_payload_at(
            &self.snapshot,
            CATEGORY,
            scope,
            "tier2_unavailable",
            "analysis not ready".to_owned(),
            || time,
        )
    }
}

fn without_memo() -> InspectManager {
    let mut manager = InspectManager::new();
    manager.stale_rollups.disabled = true;
    manager
}

fn rollups() -> usize {
    ANALYZE_FILE_FACTS_CALLS.with(std::cell::Cell::get)
}

fn stored_contribution_key(
    cache: &InspectCache,
    category: InspectCategory,
    relative: &Path,
) -> Option<PathBuf> {
    // Path equality finds the row regardless of separator spelling. SQLite
    // deletes by exact text, so pass back the stored spelling as reuse does.
    cache
        .contribution_freshness(category)
        .unwrap()
        .into_iter()
        .map(|(key, _)| key)
        .find(|key| key.as_path() == relative)
}

#[test]
fn stale_rollup_scope_bytes_match_and_invalidate_on_contribution_or_aggregate_write() {
    let fixture = Fixture::new(3, false);
    let baseline = without_memo();
    let memoized = InspectManager::new();
    let generated = fixture.cache.last_full_run(CATEGORY).unwrap().unwrap() as u64;
    let assert_parity = |age| {
        let start = rollups();
        let cached: Vec<_> = fixture
            .scopes
            .iter()
            .map(|scope| {
                let actual = fixture.call(&memoized, scope, generated + age);
                assert_eq!(actual["last_complete"]["stale"], true);
                assert_eq!(actual["last_complete"]["age_s"], age);
                actual
            })
            .collect();
        assert_eq!(
            rollups() - start,
            1,
            "one shared project rollup fits all scopes at age {age}"
        );
        for (actual, scope) in cached.iter().zip(&fixture.scopes) {
            let old = fixture.call(&baseline, scope, generated + age);
            assert_eq!(
                serde_json::to_vec(actual).unwrap(),
                serde_json::to_vec(&old).unwrap()
            );
        }
        cached
    };
    let before = assert_parity(3);
    assert_eq!(before[2]["last_complete"]["payload"]["count"], 1);
    assert_eq!(before[3]["last_complete"]["payload"]["count"], 0);

    // The contributions already record whether each source is generated. Editing
    // a source in place must not force a rollup of those unchanged facts.
    fs::write(
        fixture
            .snapshot
            .project_root
            .join("packages/right/file-2.ts"),
        "export const edited = 1;\n",
    )
    .unwrap();
    let start = rollups();
    assert_eq!(
        fixture.call(&memoized, &fixture.scopes[0], generated + 3),
        before[0]
    );
    assert_eq!(rollups(), start);

    // The aggregate and its timestamp stay unchanged when only a contribution changes.
    let file = Path::new("packages/right/file-0.ts");
    let key = stored_contribution_key(&fixture.cache, CATEGORY, file).expect("fixture row exists");
    fixture
        .cache
        .delete_tier2_contribution(CATEGORY, &key)
        .unwrap();
    assert_eq!(
        stored_contribution_key(&fixture.cache, CATEGORY, file),
        None,
        "contribution deletion must remove the row"
    );
    assert_eq!(
        fixture.cache.last_full_run(CATEGORY).unwrap(),
        Some(generated as i64)
    );
    let after = assert_parity(8);
    assert_eq!(after[2]["last_complete"]["payload"]["count"], 0);

    let start = rollups();
    let time = generated + 23;
    fixture
        .cache
        .store_tier2_aggregate(
            JobKey::for_project_category(CATEGORY),
            "replacement",
            json!({"count": 100}),
        )
        .unwrap();
    let stored = fixture.call(&memoized, &fixture.scopes[0], time);
    assert_eq!(
        rollups() - start,
        1,
        "aggregate-only publication also invalidates"
    );
    assert_eq!(stored, fixture.call(&baseline, &fixture.scopes[0], time));

    memoized.evict_idle_caches();
    assert!(memoized.stale_rollups.checkout.lock().unwrap().is_none());
}

#[test]
fn stale_rollup_rechecks_transitive_resolver_configs_entry_points_and_generated_markers() {
    let fixture = Fixture::new(1, true);
    let root = &fixture.snapshot.project_root;
    let baseline = without_memo();
    let memoized = InspectManager::new();
    let time = unix_now_secs() + 10;
    let scope = &fixture.scopes[2];
    let before = fixture.call(&memoized, scope, time);
    let start = rollups();
    assert_eq!(fixture.call(&memoized, scope, time), before);
    assert_eq!(
        rollups(),
        start,
        "a warm cache does not reconstruct OXC facts"
    );

    fs::write(
        root.join("base.json"),
        ALIASES.replace("packages/right", "missing"),
    )
    .unwrap();
    let changed = fixture.call(&memoized, scope, time);
    assert_ne!(
        before, changed,
        "changing only an extended config changes liveness"
    );
    assert_eq!(changed, fixture.call(&baseline, scope, time));

    let source = root.join("packages/right/file-0.ts");
    let original = fs::read_to_string(&source).unwrap();
    fs::write(
        &source,
        format!("// Code generated by a fixture. DO NOT EDIT.\n{original}"),
    )
    .unwrap();
    let marked = fixture.call(&memoized, scope, time);
    assert_eq!(marked, fixture.call(&baseline, scope, time));
    assert!(
        marked["last_complete"]["payload"]["generated_count"]
            .as_u64()
            .unwrap()
            > 0
    );

    fs::write(
        root.join("packages/right/package.json"),
        r#"{"exports":"./file-0.ts"}"#,
    )
    .unwrap();
    let public = fixture.call(&memoized, scope, time);
    assert_ne!(
        marked, public,
        "discovery must see a new manifest without a DB write"
    );
    assert_eq!(public, fixture.call(&baseline, scope, time));
}

#[test]
#[ignore = "manual timing on a generated 2,400-file TypeScript fixture"]
fn stale_rollup_benchmark_ten_incomplete_scoped_calls() {
    const CALLS: usize = 10;
    for remove_generated_hints in [false, true] {
        let fixture = Fixture::new(1200, remove_generated_hints);
        let time = unix_now_secs();
        let baseline = without_memo();
        let memoized = InspectManager::new();
        let inventory = crate::inspect::inventory::InspectInventory::collect(
            &fixture.snapshot.project_root,
            || true,
        );
        let _inventory = Arc::new(inventory).install();
        let run = |manager: &InspectManager| {
            let start_count = rollups();
            let start = Instant::now();
            let responses = (0..CALLS)
                .map(|i| fixture.call(manager, &fixture.scopes[i % fixture.scopes.len()], time))
                .collect::<Vec<_>>();
            (responses, start.elapsed(), rollups() - start_count)
        };
        let (old, before, old_rollups) = run(&baseline);
        let (new, after, new_rollups) = run(&memoized);
        assert_eq!(old, new);
        assert_eq!((old_rollups, new_rollups), (CALLS, 1));
        let slot = memoized.stale_rollups.checkout.lock().unwrap();
        let entry = &slot.as_ref().unwrap().entries[&CATEGORY];
        eprintln!("files=2400 N={CALLS} legacy_markers={} baseline_ms={:.1} memoized_ms={:.1} baseline_rollups={old_rollups} memoized_rollups={new_rollups}",
            entry.live_reads.marker_count(), before.as_secs_f64() * 1000., after.as_secs_f64() * 1000.);
    }
}
