use super::*;
use crate::inspect::scanners::cycles::run_cycles_scan_with_oxc;

struct ScopedFixture {
    memoized: InspectManager,
    uncached: InspectManager,
    cache: InspectCache,
    snapshot: InspectSnapshot,
    category: InspectCategory,
    _dir: tempfile::TempDir,
}

impl ScopedFixture {
    fn new(category: InspectCategory) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::inspect::job::canonicalize_normalized(dir.path());
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-cache/inspect"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        Self {
            memoized: InspectManager::new(),
            uncached: without_memo(),
            cache: InspectCache::open(snapshot.inspect_dir.clone(), root).unwrap(),
            snapshot,
            category,
            _dir: dir,
        }
    }

    fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.snapshot.project_root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn job(&self, files: Vec<PathBuf>) -> InspectJob {
        let project = JobScope::for_project(&self.snapshot.project_root);
        let mut job =
            scoped_tier2_rollup_job(None, &self.snapshot, self.category, &project).unwrap();
        job.scope_files = files;
        job
    }

    fn contribution(&self, file: &str, mut facts: Value) -> FileContribution {
        facts["file"] = json!(file);
        FileContribution::new(
            self.category,
            self.snapshot.project_root.join(file),
            FileFreshness {
                mtime: UNIX_EPOCH,
                size: 0,
                content_hash: blake3::hash(b""),
            },
            facts,
        )
    }

    fn publish(&self, records: &[FileContribution]) {
        let job = self.job(
            records
                .iter()
                .map(|record| record.file_path.clone())
                .collect(),
        );
        let aggregate = roll_up_tier2_contributions(&job, records);
        self.cache
            .store_tier2_result(job.key, &job.scope_files, records, aggregate)
            .unwrap();
    }

    fn update(&self, updates: Tier2ContributionUpdates) {
        let aggregate = self.cache.latest_aggregate_any_hash(self.category).unwrap();
        let generated_at = self.cache.last_full_run(self.category).unwrap();
        self.cache
            .apply_contribution_updates_for_config(self.category, updates, &self.snapshot.config)
            .unwrap();
        assert_eq!(
            self.cache.latest_aggregate_any_hash(self.category).unwrap(),
            aggregate
        );
        assert_eq!(
            self.cache.last_full_run(self.category).unwrap(),
            generated_at
        );
    }

    fn assert_scopes(&self, file: &str, counts: [u64; 3]) -> (Arc<Entry>, [Value; 3]) {
        let generated_at = self.cache.last_full_run(self.category).unwrap().unwrap();
        let root = &self.snapshot.project_root;
        let mut shared = None;
        let responses = ["packages/left", file, "empty"]
            .into_iter()
            .zip(counts)
            .map(|(path, count)| {
                let scope = JobScope::from_roots(root, vec![root.join(path)]);
                let call = |manager: &InspectManager| {
                    manager.tier2_incomplete_payload_at(
                        &self.snapshot,
                        self.category,
                        &scope,
                        "tier2_unavailable",
                        "analysis not ready".to_owned(),
                        || generated_at as u64 + 7,
                    )
                };
                let actual = call(&self.memoized);
                let old = call(&self.uncached);
                let last_complete = &actual["last_complete"];
                assert_eq!(last_complete["stale"], true);
                assert_eq!(last_complete["generated_at"], generated_at);
                assert_eq!(last_complete["age_s"], 7);
                assert_eq!(last_complete["payload"]["count"], count, "scope {path}");
                assert_eq!(
                    serde_json::to_vec(&actual).unwrap(),
                    serde_json::to_vec(&old).unwrap(),
                    "scope {path}"
                );

                let slot = self.memoized.stale_rollups.checkout.lock().unwrap();
                let entry = &slot.as_ref().unwrap().entries[&self.category];
                if let Some(first) = &shared {
                    assert!(
                        Arc::ptr_eq(first, entry),
                        "scope {path} should reuse the rollup"
                    );
                } else {
                    shared = Some(Arc::clone(entry));
                }
                actual
            })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        (shared.unwrap(), responses)
    }

    fn stamp(&self) -> Stamp {
        let checkout = self.memoized.stale_rollups.checkout.lock().unwrap();
        let checkout = checkout.as_ref().unwrap();
        Stamp {
            reader: Arc::clone(&checkout.reader),
            version: checkout.version,
        }
    }
}

#[test]
fn cycles_match_scoped_bytes_after_a_contribution_is_removed() {
    let fixture = ScopedFixture::new(InspectCategory::Cycles);
    let target = "packages/left/a.ts";
    let removed = "packages/right/c.ts";
    let files = vec![
        fixture.write(target, "import './b';\n"),
        fixture.write("packages/left/b.ts", "import '../right/c';\n"),
        fixture.write(removed, "import '../left/a';\n"),
    ];
    let oxc = crate::inspect::oxc_engine::analyze_files(
        &fixture.snapshot.project_root,
        &files,
        AnalyzeOptions::default(),
    )
    .unwrap();
    let job = fixture.job(files);
    let scan = run_cycles_scan_with_oxc(&job, Some(&oxc)).outcome.unwrap();
    assert_eq!(scan.aggregate["count"], 1);
    fixture
        .cache
        .store_tier2_result(
            job.key,
            &scan.scanned_files,
            &scan.contributions,
            scan.aggregate,
        )
        .unwrap();

    let (before, [directory, file, _]) = fixture.assert_scopes(target, [1, 1, 0]);
    assert_eq!(directory["last_complete"]["payload"]["largest"], 2);
    assert_eq!(
        file["last_complete"]["payload"]["items"][0]["files"],
        json!([target])
    );
    let stamp = fixture.stamp();
    let removed = Path::new(removed);
    let key = stored_contribution_key(&fixture.cache, fixture.category, removed)
        .expect("fixture row exists");
    fixture.update(Tier2ContributionUpdates {
        deletes: vec![key],
        ..Default::default()
    });
    assert_eq!(
        stored_contribution_key(&fixture.cache, fixture.category, removed),
        None,
        "contribution deletion must remove the row"
    );
    assert!(!stamp.is_current());
    let (after, _) = fixture.assert_scopes(target, [0, 0, 0]);
    assert!(!Arc::ptr_eq(&before, &after));
}

#[test]
fn duplicates_match_scoped_bytes_after_contributions_and_expected_mirrors_change() {
    let mut fixture = ScopedFixture::new(InspectCategory::Duplicates);
    let target = "packages/left/a.ts";
    let local = "packages/left/c.ts";
    let fragment = |file, hash: &str| {
        fixture.contribution(
            file,
            json!({"line_count": 20, "fragments": [[hash, 1, 10, 300]]}),
        )
    };
    fixture.publish(&[
        fragment(target, "cross-package"),
        fragment("packages/right/b.ts", "cross-package"),
        fragment(local, "local"),
        fragment("packages/left/d.ts", "local"),
    ]);

    let (before, [directory, file, _]) = fixture.assert_scopes(target, [2, 1, 0]);
    assert_eq!(
        directory["last_complete"]["payload"]["duplicated_lines"],
        30
    );
    assert_eq!(
        file["last_complete"]["payload"]["items"][0]["files"],
        json!([format!("{target}:1-10")])
    );
    let stamp = fixture.stamp();
    fixture.update(Tier2ContributionUpdates {
        upserts: vec![fixture.contribution(local, json!({"line_count": 20, "fragments": []}))],
        ..Default::default()
    });
    assert!(!stamp.is_current());
    let (updated, _) = fixture.assert_scopes(target, [1, 1, 0]);
    assert!(!Arc::ptr_eq(&before, &updated));

    let stamp = fixture.stamp();
    Arc::make_mut(&mut fixture.snapshot.config)
        .inspect
        .duplicates
        .expected_mirrors = vec![[
        "packages/left/**".to_owned(),
        "packages/right/**".to_owned(),
    ]];
    let (suppressed, _) = fixture.assert_scopes(target, [0, 0, 0]);
    assert!(
        stamp.is_current(),
        "mirror configuration changed without a database write"
    );
    assert!(!Arc::ptr_eq(&updated, &suppressed));
}

#[test]
fn complexity_matches_scoped_bytes_after_contributions_and_package_roles_change() {
    let fixture = ScopedFixture::new(InspectCategory::Complexity);
    let target = "packages/left/tool/a.ts";
    let product = "packages/left/b.ts";
    let manifest = "packages/left/tool/package.json";
    fixture.write(manifest, r#"{"exports":"./a.ts"}"#);
    let function = |file, complexity| {
        fixture.contribution(
            file,
            json!({
                "language": "typescript",
                "functions": [{"function": "check", "line": 1, "complexity": complexity}],
            }),
        )
    };
    fixture.publish(&[function(target, 20), function(product, 12)]);

    let (before, [directory, file, _]) = fixture.assert_scopes(target, [2, 1, 0]);
    assert_eq!(
        directory["last_complete"]["payload"]["items"][0]["file"],
        target
    );
    assert_eq!(file["last_complete"]["payload"]["worst"]["complexity"], 20);

    let stamp = fixture.stamp();
    fixture.write(manifest, r#"{"private":true}"#);
    let (reranked, [directory, _, _]) = fixture.assert_scopes(target, [2, 1, 0]);
    assert!(
        stamp.is_current(),
        "the package manifest changed without a database write"
    );
    assert!(!Arc::ptr_eq(&before, &reranked));
    assert_eq!(
        directory["last_complete"]["payload"]["items"][0]["file"],
        product
    );
    assert_eq!(
        directory["last_complete"]["payload"]["worst"]["file"],
        target
    );

    fixture.update(Tier2ContributionUpdates {
        upserts: vec![function(product, 4)],
        ..Default::default()
    });
    assert!(!stamp.is_current());
    let (updated, [directory, _, _]) = fixture.assert_scopes(target, [1, 1, 0]);
    assert!(!Arc::ptr_eq(&reranked, &updated));
    assert_eq!(
        directory["last_complete"]["payload"]["items"][0]["file"],
        target
    );
}
