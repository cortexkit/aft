use super::*;
use aft_store::ids::Generation;

struct Fixture {
    store: Store,
    roots: [PathBuf; 2],
    victim: PathBuf,
    bytes: u64,
}

/// Distinct, ordinary text leaves enough real posting bytes for the ratio
/// check without allocating production-sized files.
fn distinct_text(n: u32) -> String {
    let mut word = n + 1;
    (0..640)
        .map(|_| {
            word = word.wrapping_mul(1664525).wrapping_add(1013904223);
            char::from(b'a' + (word >> 20) as u8 % 26)
        })
        .collect()
}

impl Fixture {
    fn new() -> Self {
        Self::with_unused_code(180)
    }

    /// `code_files` of the files that no checkout has any more are code, so
    /// they left extracted records behind.
    fn with_unused_code(code_files: u32) -> Self {
        Self::from_projects(code_files, ["original", "original"])
    }

    /// The left and the right checkout keep a few files of these projects,
    /// which are gone. Each project left one large segment behind. Of two
    /// projects, each checkout also keeps a text the other project never
    /// had: a segment whose units are all in the other one as well would be
    /// retired rather than cleaned.
    fn from_projects(code_files: u32, projects: [&str; 2]) -> Self {
        Self::with_live_text(code_files, projects, u32::from(projects[0] != projects[1]))
    }

    fn with_live_text(code_files: u32, projects: [&str; 2], live_text: u32) -> Self {
        let mut store = Store::new();
        store.upkeep.limits = clean::Limits {
            min_segment: 16 << 10,
            min_freed: 24 << 10,
            max_written: 128 << 10,
            source_batch: u64::MAX,
            grace: Duration::ZERO,
        };
        let mut gone: Vec<PathBuf> = Vec::new();
        let sources = [0, 1].map(|which| {
            if which == 1 && projects[0] == projects[1] {
                return gone[0].clone();
            }
            let project = store.project(projects[which]);
            for side in ["left", "right"] {
                write(
                    &project,
                    &format!("src/{side}.rs"),
                    &format!("pub fn {side}() {{ crate::util::callee(); }}\n"),
                );
            }
            let first = 1_000 * which as u32;
            for n in first..first + 180 {
                write(&project, &format!("unused/{n}.txt"), &distinct_text(n));
                if n < first + code_files {
                    write(
                        &project,
                        &format!("unused/stale_{n}.rs"),
                        &format!("pub fn stale_{n}() -> u32 {{ {n} }}\n"),
                    );
                }
            }
            let checkout = store.bind(&project);
            checkout.build().unwrap();
            assert!(matches!(checkout.fold().unwrap(), fold::Folded::Done(_)));
            gone.push(project.clone());
            project
        });
        let family = store.family();
        let snapshot = family.snapshot().unwrap();
        let largest = snapshot
            .manifest()
            .segments()
            .iter()
            .max_by_key(|entry| entry.len)
            .unwrap();
        let victim = snapshot.segment_path(largest.id).unwrap();
        let bytes = largest.len;
        let mut writer = family.try_write().unwrap().unwrap();
        let roots = ["left", "right"].map(|side| {
            let root = store.project(side);
            let own = format!("src/{side}.rs");
            write(
                &root,
                &own,
                &format!("pub fn {side}() {{ crate::util::callee(); }}\n"),
            );
            root
        });
        let states = roots
            .iter()
            .zip(["left", "right"])
            .zip(&sources)
            .enumerate()
            .map(|(which, ((root, side), source))| {
                let first = if projects[0] == projects[1] {
                    0
                } else {
                    1_000 * which as u32
                };
                let text = (first..first + live_text)
                    .map(|n| {
                        let name = format!("unused/{n}.txt");
                        write(root, &name, &distinct_text(n));
                        name.into_bytes()
                    })
                    .collect::<BTreeSet<_>>();
                let state = snapshot
                    .checkout_state(checkout_id(source))
                    .unwrap()
                    .unwrap();
                let other = if side == "left" {
                    b"src/right.rs".as_slice()
                } else {
                    b"src/left.rs".as_slice()
                };
                let (records, fragments) = state
                    .paths()
                    .iter()
                    .enumerate()
                    .filter(|(_, path)| {
                        (!path.path.starts_with(b"unused/") && path.path.as_slice() != other)
                            || text.contains(path.path.as_slice())
                    })
                    .map(|(i, path)| (path.clone(), state.fragment(i)))
                    .unzip();
                let reduced = CheckoutState::new(state.git.clone(), state.conversion, records)
                    .unwrap()
                    .with_root(root)
                    .with_fragments_for(fragments, state.graph_extractor().unwrap())
                    .unwrap();
                writer
                    .write_state(checkout_id(root), &reduced.encode())
                    .unwrap()
            })
            .collect();
        let publication = writer
            .publish(&Publication {
                states,
                retire_checkouts: gone.iter().map(|project| checkout_id(project)).collect(),
                ..Publication::default()
            })
            .unwrap();
        assert_eq!(publication.sync, aft_store::family::PublishSync::Synced);
        drop(snapshot);
        writer.reclaim().unwrap();
        Self {
            store,
            roots,
            victim,
            bytes,
        }
    }

    fn pass(&mut self) -> UpkeepReport {
        self.store.pass(SystemTime::now(), &self.roots)
    }

    fn generation(&self) -> Generation {
        self.store.family().snapshot().unwrap().generation()
    }

    fn add_missing_checkout(&self, name: &str) {
        let family = self.store.family();
        let missing = self.store.dir.path().join(name);
        let mut writer = family.try_write().unwrap().unwrap();
        let state = family
            .snapshot()
            .unwrap()
            .checkout_state(checkout_id(&self.roots[0]))
            .unwrap()
            .unwrap()
            .with_root(&missing);
        let state = writer
            .write_state(checkout_id(&missing), &state.encode())
            .unwrap();
        assert_eq!(
            writer
                .publish(&Publication {
                    states: vec![state],
                    ..Publication::default()
                })
                .unwrap()
                .sync,
            aft_store::family::PublishSync::Synced
        );
    }
}

fn visible(view: &CheckoutView) -> (Vec<String>, Vec<String>, String, Vec<PathBuf>) {
    (
        candidates_for(view, "left"),
        candidates_for(view, "right"),
        callers_of(view, "src/util.rs", "callee"),
        view.dead_code_snapshot_shared(&NoEntryPoints)
            .unwrap()
            .files
            .clone(),
    )
}

#[test]
fn cleaning_preserves_different_units_read_by_two_checkouts_and_matches_cold_builds() {
    let mut fixture = Fixture::new();
    let states = fixture
        .store
        .family()
        .snapshot()
        .unwrap()
        .manifest()
        .checkouts()
        .to_vec();
    let before = fixture
        .roots
        .each_ref()
        .map(|root| visible(&fixture.store.bind(root).view().unwrap()));
    assert!(before[0].0.iter().any(|file| file == "src/left.rs"));
    assert!(before[1].1.iter().any(|file| file == "src/right.rs"));
    let pass = fixture.pass();
    assert_eq!(pass.cleaned, 1, "{pass:?}");
    assert!(pass.freed_bytes >= fixture.bytes, "{pass:?}");
    assert!(!fixture.victim.exists());
    let snapshot = fixture.store.family().snapshot().unwrap();
    assert_eq!(snapshot.manifest().checkouts(), states);
    let replacement = snapshot.manifest().segments().last().unwrap();
    assert!(replacement.len * 10 < fixture.bytes);
    for (root, expected) in fixture.roots.iter().zip(before) {
        let view = fixture.store.bind(root).view().unwrap();
        assert_eq!(visible(&view), expected);
        let cold = Store::new();
        let checkout = cold.bind(root);
        checkout.build().unwrap();
        assert_eq!(visible(&checkout.view().unwrap()), expected);
    }
    drop(snapshot);
    let generation = fixture.generation();
    assert!(!fixture.pass().changed());
    assert_eq!(fixture.generation(), generation);
}

/// The state of a checkout at `root`, whose folder this makes, with a single
/// binary file: the first of a run of contents that only count up. A segment
/// with a unit for each of them is mostly unread, and one that nobody reads
/// at all would be retired instead of cleaned.
fn reader_of_first_unit(root: &Path) -> CheckoutState {
    use aft_store::checkout::StatEvidence;

    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("first.bin"), 0u32.to_le_bytes()).unwrap();
    let first = PathRecord {
        path: b"first.bin".as_slice().into(),
        kind: PathKind::Binary,
        content: ContentKey::of(&0u32.to_le_bytes()),
        mode: 0,
        link: Default::default(),
        stat: StatEvidence {
            size: 4,
            ..StatEvidence::default()
        }
        .into(),
        language: Default::default(),
    };
    CheckoutState::new(Vec::new(), Digest128::of(b""), vec![first])
        .unwrap()
        .with_root(root)
}

/// Publishes one segment of which the checkout at `root` reads a quarter, and
/// returns the segment's length.
fn publish_quarter_live(family: &Family, root: &Path) -> u64 {
    use aft_store::checkout::StatEvidence;

    let mut writer = family.try_write().unwrap().unwrap();
    let mut pending = writer.create_segment().unwrap();
    let mut text = TextSectionsBuilder::new();
    let mut paths = Vec::new();
    // Fixed-size unindexed entries give a predictable live ratio, unlike
    // a posting dictionary whose keys may be shared by many documents.
    for n in 0..1024u32 {
        let content = ContentKey::of(&n.to_le_bytes());
        text.add_unindexed(content, 4, TextStatus::Binary);
        if n < 256 {
            let name = format!("{n:04}.bin");
            std::fs::write(root.join(&name), n.to_le_bytes()).unwrap();
            paths.push(PathRecord {
                path: name.as_bytes().into(),
                kind: PathKind::Binary,
                content,
                mode: 0,
                link: Default::default(),
                stat: StatEvidence {
                    size: 4,
                    ..StatEvidence::default()
                }
                .into(),
                language: Default::default(),
            });
        }
    }
    text.write(pending.writer()).unwrap();
    let segment = writer.finish_segment(pending).unwrap();
    let state = CheckoutState::new(Vec::new(), Digest128::of(b""), paths)
        .unwrap()
        .with_root(root);
    let state = writer
        .write_state(checkout_id(root), &state.encode())
        .unwrap();
    let installed = writer
        .publish(&Publication {
            states: vec![state],
            add_segments: vec![segment],
            ..Publication::default()
        })
        .unwrap();
    assert_eq!(installed.sync, aft_store::family::PublishSync::Synced);
    drop(writer);
    family
        .snapshot()
        .unwrap()
        .manifest()
        .segment(segment)
        .unwrap()
        .len
}

#[test]
fn a_family_that_got_only_a_rest_of_the_write_budget_starts_the_next_pass() {
    let mut store = Store::new();
    let root = store.project("binary-files");
    let storage = store.dir.path().join("budget-storage");
    let mut names = Vec::new();
    let mut bytes = 0;
    for index in 0..3u8 {
        let id = FamilyId::from_digest(Digest128::of(&[index]));
        let family = Family::open(&storage.join("data").join(id.to_string()), id).unwrap();
        bytes = publish_quarter_live(&family, &root);
        names.push(id.to_string());
    }
    names.sort();
    // One replacement fits, a second one doesn't: each is about a quarter of
    // its source, and an attempt may use up to half of it.
    store.upkeep.limits = clean::Limits {
        min_segment: 1,
        min_freed: 1,
        max_written: bytes * 2 / 5,
        source_batch: u64::MAX,
        grace: Duration::ZERO,
    };
    store.upkeep.resume_at = Some(names[0].clone());
    let request = UpkeepRequest {
        storage: &storage,
        in_use: &[root],
        keep_for: KEEP_FOR,
        project_keep_for: &|_| None,
        now: SystemTime::now(),
    };
    // The last pass finds nothing else to do and comes round to its start.
    for (pass, next) in [(0, 1), (1, 2), (2, 2)] {
        let report = store.upkeep.run_on(
            &store.layer,
            &request,
            Instant::now() + PASS_TIME,
            true,
            &mut None,
        );
        assert_eq!(report.cleanings, 1, "pass {pass}: {report:?}");
        assert_eq!(
            store.upkeep.resume_at.as_ref(),
            Some(&names[next]),
            "pass {pass}: {report:?}"
        );
    }
}

#[test]
fn cleaning_rewrites_a_segment_with_more_than_ten_percent_live_and_settles() {
    let mut store = Store::new();
    store.upkeep.limits = clean::Limits {
        min_segment: 1,
        min_freed: 1,
        grace: Duration::ZERO,
        ..clean::Limits::default()
    };
    let root = store.project("binary-files");
    let family = store.family();
    let bytes = publish_quarter_live(&family, &root);

    let in_use = std::slice::from_ref(&root);
    let pass = store.pass(SystemTime::now(), in_use);
    assert_eq!(pass.cleanings, 1, "{pass:?}");
    assert!(pass.bytes_written * 10 > bytes, "{pass:?}");
    assert!(pass.bytes_written * 2 < bytes, "{pass:?}");
    let before = family.newest_generation().unwrap();
    store.upkeep.no_cleaning.clear();
    let pass = store.pass(SystemTime::now(), in_use);
    assert_eq!(
        (pass.bytes_written, pass.bytes_reserved),
        (0, 0),
        "{pass:?}"
    );
    assert_eq!(family.newest_generation().unwrap(), before);
}

#[test]
fn cleaning_retires_and_rewrites_in_the_same_pass_even_when_it_retires_again_next_time() {
    // Both source segments still provide indexed text. Retirement alone
    // would drop a source that has no remaining reader, without rewriting it.
    let two_sources = || Fixture::with_live_text(180, ["one", "two"], 1);
    let mut sizing = two_sources();
    sizing.store.upkeep.limits.source_batch = sizing.bytes;
    let first_bytes = std::cell::Cell::new(0);
    let family = sizing.store.family();
    let before = sizing.generation();
    let held = sizing.store.bind(&sizing.roots[0]).view().unwrap();
    let answer = visible(&held);
    let mut pass = CleaningPass::new(sizing.store.upkeep.limits);
    let outcome = sizing
        .store
        .upkeep
        .clean_steps(
            &family,
            family.snapshot().unwrap(),
            &sizing.store.layer,
            SystemTime::now(),
            Instant::now() + PASS_TIME,
            &|| first_bytes.get() != 0,
            &mut pass,
            |cleaned, _| first_bytes.set(cleaned.bytes_written),
        )
        .unwrap();
    assert!(matches!(outcome, Visit::Stopped));
    assert!(first_bytes.get() > 0);
    assert_eq!(sizing.generation(), before.next());
    assert_eq!(visible(&held), answer);
    assert_eq!(sizing.pass().cleanings, 1);
    assert_eq!(
        visible(&sizing.store.bind(&sizing.roots[0]).view().unwrap()),
        answer
    );

    let mut fixture = two_sources();
    fixture.store.upkeep.limits.source_batch = fixture.bytes;
    fixture.store.upkeep.limits.max_written = first_bytes.get();
    for (index, ghost) in ["missing-one", "missing-two"].into_iter().enumerate() {
        fixture.add_missing_checkout(ghost);
        let before = fixture.generation();
        let report = fixture.pass();
        assert_eq!(
            (report.gone, report.cleaned, report.cleanings),
            (1, 1, 1),
            "{ghost}: {report:?}"
        );
        assert_eq!(fixture.generation(), before.next().next());
        assert!(
            report.bytes_written + report.bytes_reserved <= fixture.store.upkeep.limits.max_written
        );
        if index == 0 {
            assert!(report.write_limited, "{report:?}");
        }
        fixture.store.upkeep.limits.max_written = 128 << 10;
    }
    assert!(!fixture.pass().changed());
}

#[test]
fn cleaning_commits_more_than_one_batch_in_a_pass() {
    let mut fixture = Fixture::from_projects(180, ["one", "two"]);
    fixture.store.upkeep.limits.source_batch = fixture.bytes;
    let before = fixture.generation();
    let report = fixture.pass();
    assert_eq!(
        (report.surveyed, report.cleaned, report.cleanings),
        (1, 1, 2),
        "{report:?}"
    );
    assert_eq!(fixture.generation(), before.next().next());
    assert!(!fixture.pass().changed());
}

#[test]
fn cleaning_does_not_spend_survey_slots_on_small_or_remembered_families() {
    let mut fixture = Fixture::new();
    fixture.store.upkeep.limits.grace = DAY;
    let data = fixture.store.storage().join("data");
    let mut names = Vec::new();
    for i in 0..96u64 {
        let name = format!("{i:032x}");
        std::fs::create_dir(data.join(&name)).unwrap();
        names.push(name);
    }
    fixture.store.upkeep.resume_at = Some(names[0].clone());
    let first = fixture.pass();
    assert_eq!(
        (first.families, first.surveyed, first.cleaned),
        (97, 1, 0),
        "{first:?}"
    );
    let second = fixture.pass();
    assert_eq!(
        (second.families, second.surveyed, second.cleaned),
        (97, 0, 0),
        "{second:?}"
    );
}

#[test]
fn cleaning_caps_deep_surveys_and_resumes_with_the_unseen_families() {
    let mut store = Store::new();
    let root = store.dir.path().join("sample");
    let checkout = checkout_id(&root);
    let sample = reader_of_first_unit(&root).encode();
    // Keep only the test families in this pass's storage directory.
    let storage = store.dir.path().join("survey-storage");
    store.upkeep.limits.min_segment = 16 << 10;
    store.upkeep.limits.min_freed = 24 << 10;
    store.upkeep.limits.grace = DAY;
    for index in 0..SURVEYS_PER_PASS + 3 {
        let id = FamilyId::from_digest(Digest128::of(&index.to_le_bytes()));
        let family = Family::open(&storage.join("data").join(id.to_string()), id).unwrap();
        let mut writer = family.try_write().unwrap().unwrap();
        let mut pending = writer.create_segment().unwrap();
        let mut text = aft_store::text::TextSectionsBuilder::new();
        for n in 0..1024u32 {
            text.add_unindexed(
                ContentKey::of(&n.to_le_bytes()),
                7,
                aft_store::text::TextStatus::Binary,
            );
        }
        text.write(pending.writer()).unwrap();
        let segment = writer.finish_segment(pending).unwrap();
        let state = writer.write_state(checkout, &sample).unwrap();
        assert_eq!(
            writer
                .publish(&Publication {
                    states: vec![state],
                    add_segments: vec![segment],
                    ..Publication::default()
                })
                .unwrap()
                .sync,
            aft_store::family::PublishSync::Synced
        );
    }
    let request = UpkeepRequest {
        storage: &storage,
        in_use: &[root],
        keep_for: KEEP_FOR,
        project_keep_for: &|_| None,
        now: SystemTime::now(),
    };
    let mut run = || {
        store.upkeep.run_on(
            &store.layer,
            &request,
            Instant::now() + PASS_TIME,
            true,
            &mut None,
        )
    };
    let first = run();
    assert_eq!(
        (first.families, first.surveyed),
        (SURVEYS_PER_PASS, SURVEYS_PER_PASS),
        "{first:?}"
    );
    let second = run();
    assert_eq!(
        (second.families, second.surveyed),
        (SURVEYS_PER_PASS + 3, 3),
        "{second:?}"
    );
}

#[test]
fn cleaning_stops_after_a_visible_publication_that_could_not_sync_on_a_full_disk() {
    let mut fixture = Fixture::from_projects(180, ["one", "two"]);
    fixture.store.upkeep.limits.source_batch = fixture.bytes;
    let before = fixture.generation();
    let held = fixture.store.bind(&fixture.roots[0]).view().unwrap();
    let answer = visible(&held);
    let report = aft_store::family::with_manifest_sync_error_for_test(
        std::io::ErrorKind::StorageFull.into(),
        || fixture.pass(),
    );
    assert_eq!(report.cleanings, 1, "{report:?}");
    assert_eq!(fixture.generation(), before.next());
    assert_eq!(visible(&held), answer);
    assert_eq!(
        visible(&fixture.store.bind(&fixture.roots[0]).view().unwrap()),
        answer
    );
}

/// Every record that some segment of the family still holds.
fn records(snapshot: &Snapshot) -> BTreeSet<aft_store::content::RecordKey> {
    let cache = Arc::new(BlockCache::new(1 << 20));
    let mut keys = BTreeSet::new();
    for entry in snapshot.manifest().segments() {
        let segment = snapshot
            .open_shared_segment(entry.id, &known_sections(), &cache)
            .unwrap();
        if let Some(content) = aft_store::content::ContentSegment::open(&segment).unwrap() {
            keys.extend((0..content.len()).map(|ordinal| content.key(ordinal).unwrap()));
        }
    }
    keys
}

#[test]
fn cleaning_keeps_every_record_while_a_checkout_has_another_extractors_graph() {
    // Few enough records that keeping them all still leaves the segment mostly unread.
    let mut fixture = Fixture::with_unused_code(10);
    let family = fixture.store.family();
    let snapshot = family.snapshot().unwrap();
    let checkout = checkout_id(&fixture.roots[0]);
    let state = snapshot.checkout_state(checkout).unwrap().unwrap();
    let fragments = (0..state.paths().len())
        .map(|position| state.fragment(position))
        .collect();
    let earlier = CheckoutState::new(state.git.clone(), state.conversion, state.paths().to_vec())
        .unwrap()
        .with_root(&fixture.roots[0])
        .with_fragments_for(fragments, "an earlier extractor")
        .unwrap();
    let mut writer = family.try_write().unwrap().unwrap();
    let earlier = writer.write_state(checkout, &earlier.encode()).unwrap();
    let _ = writer
        .publish(&Publication {
            states: vec![earlier],
            ..Publication::default()
        })
        .unwrap();
    drop(writer);
    let held = records(&snapshot);
    drop(snapshot);
    assert!(held.len() > 10);
    let before = visible(&fixture.store.bind(&fixture.roots[1]).view().unwrap());

    let pass = fixture.pass();
    assert_eq!(pass.cleaned, 1, "{pass:?}");
    assert!(!fixture.victim.exists());
    let snapshot = family.snapshot().unwrap();
    assert_eq!(records(&snapshot), held);
    let now = snapshot.checkout_state(checkout).unwrap().unwrap();
    assert_eq!(now.graph_extractor(), Some("an earlier extractor"));
    drop(snapshot);
    assert_eq!(
        visible(&fixture.store.bind(&fixture.roots[1]).view().unwrap()),
        before
    );
}

#[test]
fn cleaning_keeps_a_held_view_until_the_next_reclaim() {
    let mut fixture = Fixture::new();
    let hold = fixture.store.bind(&fixture.roots[0]).view().unwrap();
    let before = visible(&hold);
    assert_eq!(fixture.pass().cleaned, 1);
    assert!(fixture.victim.exists());
    assert_eq!(visible(&hold), before);
    drop(hold);
    assert!(fixture.pass().freed_bytes >= fixture.bytes);
    assert!(!fixture.victim.exists());
}

struct NoEntryPoints;
impl crate::data_layer::dead_code_snapshot::EntryPoints for NoEntryPoints {
    fn resolve(&self, _: &Path, _: &[PathBuf]) -> BTreeSet<PathBuf> {
        BTreeSet::new()
    }
}

#[test]
fn cleaning_keeps_the_live_engine_overlay_and_dead_code_memos() {
    let mut fixture = Fixture::new();
    let checkout = fixture.store.bind(&fixture.roots[0]);
    let base = checkout.view().unwrap();
    base.dead_code_snapshot_shared(&NoEntryPoints).unwrap();
    assert!(base.dead_code_snapshot_held());
    write(
        &fixture.roots[0],
        "src/lib.rs",
        "mod util;\npub fn overlay() { util::callee(); }\n",
    );
    checkout.record_paths(&[b"src/lib.rs".to_vec()]).unwrap();
    assert!(checkout.refresh_callgraph().unwrap().is_some());
    let old = checkout.view().unwrap();
    let before = visible(&old);
    assert!(before.2.contains("src/lib.rs"));
    old.dead_code_snapshot_shared(&NoEntryPoints).unwrap();
    assert!(old.dead_code_snapshot_held());
    let work = source_work_for_test(&fixture.roots[0]);

    assert_eq!(fixture.pass().cleaned, 1);
    checkout
        .advance_idle_publication(fixture.generation())
        .unwrap();
    let next = checkout.view().unwrap();
    assert_eq!(next.published.snapshot().generation(), fixture.generation());
    assert_eq!(visible(&next), before);
    assert!(next.dead_code_snapshot_held());
    assert!(Arc::ptr_eq(
        &base.published.dead_code,
        &next.published.dead_code
    ));
    assert!(Arc::ptr_eq(
        old.refreshed.as_ref().unwrap(),
        next.refreshed.as_ref().unwrap()
    ));
    let engine = checkout.engine.lock().unwrap();
    let engine = engine
        .as_ref()
        .expect("cleaning must not discard the engine");
    assert!(Arc::ptr_eq(&engine.published, &next.published));
    assert!(engine.applied.contains_key(b"src/lib.rs".as_slice()));
    assert_eq!(source_work_for_test(&fixture.roots[0]), work);
}

#[test]
fn cleaning_stands_down_if_a_publication_wins_or_a_builder_holds_scratch() {
    let fixture = Fixture::new();
    let family = fixture.store.family();
    let plan = |snapshot: &Snapshot| match clean::survey(
        snapshot,
        &fixture.store.layer,
        &fixture.store.family_dir(),
        fixture.store.upkeep.limits,
        fixture.store.upkeep.limits.max_written,
        usize::MAX,
        SystemTime::now(),
        &|| false,
    )
    .unwrap()
    {
        clean::Survey::Ready(plan) => plan,
        _ => panic!("expected a plan"),
    };
    let snapshot = family.snapshot().unwrap();
    let old_plan = plan(&snapshot);
    let state = snapshot
        .checkout_state(checkout_id(&fixture.roots[0]))
        .unwrap()
        .unwrap();
    let mut writer = family.try_write().unwrap().unwrap();
    let published_state = writer
        .write_state(checkout_id(&fixture.roots[0]), &state.encode())
        .unwrap();
    let published = writer
        .publish(&Publication {
            states: vec![published_state],
            ..Publication::default()
        })
        .unwrap();
    drop(writer);
    assert!(matches!(
        old_plan
            .publish(
                &family,
                snapshot,
                &fixture.store.layer,
                &mut clean::WriteBudget::new(fixture.store.upkeep.limits.max_written),
                Instant::now() + PASS_TIME,
                &|| false
            )
            .unwrap(),
        clean::Written::Busy
    ));
    let snapshot = family.snapshot().unwrap();
    assert_eq!(snapshot.generation(), published.generation);
    assert_eq!(
        snapshot.manifest().checkout(published_state.checkout),
        Some(&published_state)
    );
    let planned = plan(&snapshot);
    let mut writer = family.try_write().unwrap().unwrap();
    let claim = writer.claim_scratch(published_state.checkout).unwrap();
    drop(writer);
    assert!(matches!(
        planned
            .publish(
                &family,
                snapshot,
                &fixture.store.layer,
                &mut clean::WriteBudget::new(fixture.store.upkeep.limits.max_written),
                Instant::now() + PASS_TIME,
                &|| false
            )
            .unwrap(),
        clean::Written::Busy
    ));
    assert_eq!(fixture.generation(), published.generation);
    drop(claim);
}

#[test]
fn cleaning_skips_small_young_and_vector_bearing_segments() {
    let mut fixture = Fixture::new();
    let real_limits = fixture.store.upkeep.limits;
    fixture.store.upkeep.limits.min_segment = fixture.bytes + 1;
    assert_eq!(fixture.pass().cleaned, 0);
    fixture.store.upkeep.no_cleaning.clear();
    fixture.store.upkeep.limits = clean::Limits {
        grace: DAY,
        ..real_limits
    };
    let now = SystemTime::now();
    assert_eq!(fixture.store.pass(now, &fixture.roots).cleaned, 0);
    assert!(fixture.victim.exists());
    assert_eq!(fixture.store.pass(now + DAY, &fixture.roots).cleaned, 1);

    use aft_store::vector::{ModelIdentity, TextDigest, VectorSectionsBuilder};
    let family = fixture.store.family();
    let mut writer = family.try_write().unwrap().unwrap();
    let mut pending = writer.create_segment().unwrap();
    let mut vectors = VectorSectionsBuilder::new(ModelIdentity {
        name: "cleaning test".into(),
        revision: "1".into(),
        dimensions: 8192,
        normalized: false,
        text_template: 1,
        chunk_template: 1,
    })
    .unwrap();
    vectors
        .add_vector(
            TextDigest::from_digest(Digest128::of(b"unused")),
            &vec![1.0; 8192],
        )
        .unwrap();
    vectors.write(pending.writer()).unwrap();
    let id = writer.finish_segment(pending).unwrap();
    let publication = writer
        .publish(&Publication {
            add_segments: vec![id],
            ..Publication::default()
        })
        .unwrap();
    assert_eq!(publication.sync, aft_store::family::PublishSync::Synced);
    drop(writer);
    let snapshot = family.snapshot().unwrap();
    assert!(snapshot.manifest().segment(id).unwrap().len > real_limits.min_freed);
    assert_eq!(fixture.store.pass(now + 2 * DAY, &fixture.roots).cleaned, 0);
    assert!(family.snapshot().unwrap().manifest().segment(id).is_some());
}

#[test]
fn cleaning_takes_fewer_segments_when_the_replacement_gets_too_large() {
    let two_victims = || Fixture::from_projects(180, ["one", "two"]);
    let clean = |fixture: &Fixture, max_written: Option<u64>| {
        let family = fixture.store.family();
        let snapshot = family.snapshot().unwrap();
        let limits = fixture.store.upkeep.limits;
        let clean::Survey::Ready(mut plan) = clean::survey(
            &snapshot,
            &fixture.store.layer,
            &fixture.store.family_dir(),
            limits,
            limits.max_written,
            usize::MAX,
            SystemTime::now(),
            &|| false,
        )
        .unwrap() else {
            panic!("expected a plan")
        };
        plan.max_written = max_written.unwrap_or(plan.max_written);
        let deadline = Instant::now() + PASS_TIME;
        let layer = DataLayer::new(1 << 20, 1);
        let mut budget = clean::WriteBudget::new(limits.max_written);
        match plan.publish(&family, snapshot, &layer, &mut budget, deadline, &|| false) {
            Ok(clean::Written::Cleaned(cleaned)) => {
                assert_eq!(budget.written, cleaned.bytes_written);
                assert!(budget.written + budget.reserved <= limits.max_written);
                if let Some(cap) = max_written {
                    assert!(budget.reserved >= cap);
                }
                cleaned
            }
            _ => panic!("expected cleaned segments"),
        }
    };
    let all = clean(&two_victims(), None);
    assert!(all.victims.len() > 1, "{all:?}");

    let fixture = two_victims();
    let before = visible(&fixture.store.bind(&fixture.roots[0]).view().unwrap());
    let fewer = clean(&fixture, Some(all.bytes_written - 1));
    assert!(fewer.victims.len() < all.victims.len(), "{fewer:?}");
    let rest = clean(&fixture, None);
    assert!(!rest.victims.is_empty());
    assert_eq!(
        visible(&fixture.store.bind(&fixture.roots[0]).view().unwrap()),
        before
    );
}

#[test]
fn a_replacement_that_used_up_a_whole_pass_is_tried_smaller_in_the_next_one() {
    let two_victims = || Fixture::from_projects(180, ["one", "two"]);
    let mut whole = two_victims();
    let before = whole.store.family().snapshot().unwrap();
    assert_eq!(whole.store.pass(SystemTime::now(), &whole.roots).cleaned, 1);
    let after = whole.store.family().snapshot().unwrap();
    let written = after
        .manifest()
        .segments()
        .iter()
        .filter(|entry| before.manifest().segment(entry.id).is_none())
        .map(|entry| entry.len)
        .max()
        .unwrap();

    // The estimates of these segments are too high rather than too low, so the
    // small budget only comes after the selection.
    let mut fixture = two_victims();
    let family = fixture.store.family();
    let snapshot = family.snapshot().unwrap();
    let limits = fixture.store.upkeep.limits;
    let Ok(clean::Survey::Ready(mut plan)) = clean::survey(
        &snapshot,
        &fixture.store.layer,
        &fixture.store.family_dir(),
        limits,
        limits.max_written,
        usize::MAX,
        SystemTime::now(),
        &|| false,
    ) else {
        panic!("expected a plan")
    };
    plan.max_written = written - 1;
    let selected = plan.victims();
    let left = match plan.publish(
        &family,
        snapshot,
        &DataLayer::new(1 << 20, 1),
        &mut clean::WriteBudget::new(written - 1),
        Instant::now() + PASS_TIME,
        &|| false,
    ) {
        Ok(clean::Written::TooMany(left)) => left,
        _ => panic!("the first attempt must use up the budget"),
    };
    assert!(0 < left && left < selected, "{left} of {selected}");

    // With room for all of them, the next attempt still keeps to that number.
    // After it succeeded, the rest follows without a limit.
    let dir = fixture.store.family_dir();
    fixture.store.upkeep.most_victims.insert(dir, left);
    let report = fixture.store.pass(SystemTime::now(), &fixture.roots);
    assert_eq!(report.cleanings, 2, "{report:?}");
    assert!(fixture.store.upkeep.most_victims.is_empty());
}

#[test]
fn cleaning_recovers_after_writer_exits_with_a_complete_staged_segment() {
    const ENV: &str = "AFT_CLEANING_CRASH_COPY";
    if let Some(dir) = std::env::var_os(ENV) {
        let family = Family::open(Path::new(&dir), family()).unwrap();
        let snapshot = family.snapshot().unwrap();
        let limits = clean::Limits {
            min_segment: 16 << 10,
            min_freed: 24 << 10,
            max_written: 128 << 10,
            source_batch: u64::MAX,
            grace: Duration::ZERO,
        };
        let clean::Survey::Ready(plan) = clean::survey(
            &snapshot,
            &DataLayer::new(1 << 20, 1),
            Path::new(&dir),
            limits,
            limits.max_written,
            usize::MAX,
            SystemTime::now(),
            &|| false,
        )
        .unwrap() else {
            panic!("expected a plan")
        };
        let _ = plan.publish(
            &family,
            snapshot,
            &DataLayer::new(1 << 20, 1),
            &mut clean::WriteBudget::new(limits.max_written),
            Instant::now() + PASS_TIME,
            &|| false,
        );
        panic!("writer should have exited before publishing");
    }
    let mut fixture = Fixture::new();
    let before = fixture.generation();
    let answer = visible(&fixture.store.bind(&fixture.roots[0]).view().unwrap());
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(
            concat!(
                module_path!(),
                "::cleaning_recovers_after_writer_exits_with_a_complete_staged_segment"
            )
            .split_once("::")
            .unwrap()
            .1,
        )
        .env(ENV, fixture.store.family_dir())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    assert_eq!(fixture.generation(), before);
    assert_eq!(
        visible(&fixture.store.bind(&fixture.roots[0]).view().unwrap()),
        answer
    );
    let tmp = fixture.store.family_dir().join("tmp");
    assert!(std::fs::read_dir(&tmp).unwrap().next().is_some());
    fixture.store.upkeep.limits.min_segment = u64::MAX;
    assert_eq!(fixture.pass().cleaned, 0);
    assert!(std::fs::read_dir(&tmp).unwrap().next().is_none());
}

#[test]
fn cleaning_leaves_a_damaged_victim_and_logs_once() {
    use std::io::{Read as _, Seek, SeekFrom, Write as _};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SkipEvents(Arc<AtomicUsize>);
    impl tracing::Subscriber for SkipEvents {
        fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
            meta.fields().field("cleaning_skipped").is_some()
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            assert_eq!(*event.metadata().level(), tracing::Level::INFO);
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    let mut store = Store::new();
    let root = store.indexed("healthy");
    let before = answers(&store.bind(&root));
    let family = store.family();
    let mut writer = family.try_write().unwrap().unwrap();
    let mut pending = writer.create_segment().unwrap();
    let mut text = aft_store::text::TextSectionsBuilder::new();
    for n in 0..1024u32 {
        text.add_unindexed(
            ContentKey::of(&n.to_le_bytes()),
            7,
            aft_store::text::TextStatus::Binary,
        );
    }
    text.write(pending.writer()).unwrap();
    let id = writer.finish_segment(pending).unwrap();
    let reader = reader_of_first_unit(&store.dir.path().join("reader"));
    let state = writer
        .write_state(checkout_id(reader.root().unwrap()), &reader.encode())
        .unwrap();
    let installed = writer
        .publish(&Publication {
            add_segments: vec![id],
            states: vec![state],
            ..Publication::default()
        })
        .unwrap();
    drop(writer);
    let victim = family.snapshot().unwrap().segment_path(id).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&victim)
        .unwrap();
    // Break the checksum on the last block of this mostly unread segment.
    let mut byte = [0];
    file.seek(SeekFrom::End(-1)).unwrap();
    file.read_exact(&mut byte).unwrap();
    file.seek(SeekFrom::End(-1)).unwrap();
    file.write_all(&[!byte[0]]).unwrap();
    drop(file);
    store.upkeep.limits = clean::Limits {
        min_segment: 16 << 10,
        min_freed: 24 << 10,
        max_written: 128 << 10,
        source_batch: u64::MAX,
        grace: Duration::ZERO,
    };
    let count = Arc::new(AtomicUsize::new(0));
    let in_use = [root.clone(), reader.root().unwrap().to_path_buf()];
    tracing::subscriber::with_default(SkipEvents(Arc::clone(&count)), || {
        assert_eq!(store.pass(SystemTime::now(), &in_use).cleaned, 0);
        assert_eq!(store.pass(SystemTime::now(), &in_use).cleaned, 0);
    });
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(
        family.snapshot().unwrap().generation(),
        installed.generation
    );
    assert!(victim.is_file());
    assert_eq!(answers(&store.bind(&root)), before);
}
