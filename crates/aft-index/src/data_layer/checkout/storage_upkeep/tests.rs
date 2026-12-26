use super::super::composed_checks::{callers_of, candidates_for, family, write};
use super::*;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const KEEP_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);

struct Store {
    dir: tempfile::TempDir,
    layer: Arc<DataLayer>,
    upkeep: StorageUpkeep,
}

impl Store {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            layer: Arc::new(DataLayer::new(8 << 20, 2)),
            upkeep: StorageUpkeep::default(),
        }
    }

    fn storage(&self) -> PathBuf {
        self.dir.path().join("storage")
    }

    fn family_dir(&self) -> PathBuf {
        self.storage()
            .join("data")
            .join(family().digest().to_string())
    }

    fn family(&self) -> Family {
        Family::open(&self.family_dir(), family()).unwrap()
    }

    /// A folder with a small project in it, not indexed yet.
    fn project(&self, name: &str) -> PathBuf {
        let root = self.dir.path().join(name);
        write(&root, "Cargo.toml", "[package]\nname = \"demo\"\n");
        write(
            &root,
            "src/lib.rs",
            "mod util;\npub fn caller() { util::callee(); }\n",
        );
        write(&root, "src/util.rs", "pub fn callee() {}\n");
        write(&root, "src/other.rs", "pub fn other() {}\n");
        write(&root, "src/more.rs", "pub fn more() {}\n");
        root
    }

    fn bind(&self, root: &Path) -> Checkout {
        Checkout::bind(Arc::clone(&self.layer), &self.family_dir(), family(), root).unwrap()
    }

    /// [`Self::project`], with its index published and queried now.
    fn indexed(&self, name: &str) -> PathBuf {
        let root = self.project(name);
        let checkout = self.bind(&root);
        checkout.build().unwrap();
        assert!(checkout.view().is_some());
        root
    }

    fn pass(&mut self, now: SystemTime, in_use: &[PathBuf]) -> UpkeepReport {
        self.pass_with(now, in_use, &|_| None)
    }

    fn pass_with(
        &mut self,
        now: SystemTime,
        in_use: &[PathBuf],
        project_keep_for: &dyn Fn(&Path) -> Option<Duration>,
    ) -> UpkeepReport {
        let request = UpkeepRequest {
            storage: &self.storage(),
            in_use,
            keep_for: KEEP_FOR,
            project_keep_for,
            now,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        self.upkeep
            .run_on(&self.layer, &request, deadline, true, &mut None)
    }

    fn checked_pass(&mut self, now: SystemTime) -> UpkeepReport {
        let request = UpkeepRequest {
            storage: &self.storage(),
            in_use: &[],
            keep_for: KEEP_FOR,
            project_keep_for: &|_| None,
            now,
        };
        self.upkeep.run_checked_on(
            &self.layer,
            &request,
            Instant::now() + Duration::from_secs(60),
        )
    }

    fn holds(&self, root: &Path) -> bool {
        self.family().has_publication(checkout_id(root))
    }

    /// Segments on disk, and those the newest generation names.
    fn segments(&self) -> (usize, usize) {
        let on_disk = std::fs::read_dir(self.family_dir().join("segments"))
            .unwrap()
            .count();
        let named = self.family().snapshot().unwrap();
        (on_disk, named.manifest().segments().len())
    }

    /// Dates the last use of every checkout, its last publication included.
    fn date_uses(&self, at: SystemTime) {
        let family = self.family();
        let snapshot = family.snapshot().unwrap();
        for state in snapshot.manifest().checkouts() {
            let id = state.checkout;
            for file in [
                format!("used/{id}"),
                format!("checkouts/{id}/STATE-{}", state.number),
            ] {
                std::fs::File::options()
                    .write(true)
                    .open(self.family_dir().join(file))
                    .unwrap()
                    .set_modified(at)
                    .unwrap();
            }
        }
    }
}

#[test]
fn saved_index_retirement_waits_a_day_after_a_gap_even_across_another_start() {
    let mut store = Store::new();
    let root = store.indexed("unused-during-gap");
    let before = SystemTime::UNIX_EPOCH + 100 * DAY;
    store.date_uses(before);
    assert_eq!(store.checked_pass(before).unused, 0);

    let resumed = before + 12 * DAY;
    assert_eq!(store.checked_pass(resumed).unused, 0);
    assert!(store.holds(&root));
    store.upkeep = StorageUpkeep::default();
    assert_eq!(store.checked_pass(resumed + DAY / 2).unused, 0);
    assert!(store.holds(&root));
    assert_eq!(store.checked_pass(resumed + DAY).unused, 1);
}

/// How many checkouts the pass retired. It may give back a few bytes of
/// older generations besides.
fn retired(report: UpkeepReport) -> usize {
    report.gone + report.unused
}

fn answers(checkout: &Checkout) -> (Vec<String>, String) {
    let view = checkout.view().unwrap();
    (
        candidates_for(&view, "callee"),
        callers_of(&view, "src/util.rs", "callee"),
    )
}

#[test]
fn a_deleted_checkout_goes_without_a_publication() {
    let mut store = Store::new();
    let main = store.indexed("main");
    let worker = store.project("worker");
    let only_here = "pub fn only_in_the_worker() {}\n".repeat(400);
    write(&worker, "src/own.rs", &only_here);
    store.bind(&worker).build().unwrap();
    let before = answers(&store.bind(&main));
    std::fs::remove_dir_all(&worker).unwrap();

    let report = store.pass(SystemTime::now(), &[]);
    assert_eq!((report.gone, report.unused), (1, 0), "{report:?}");
    assert!(report.freed_bytes > 0, "{report:?}");
    assert!(!store.holds(&worker) && store.holds(&main));
    let (on_disk, named) = store.segments();
    assert_eq!(on_disk, named);
    assert_eq!(answers(&store.bind(&main)), before);
    let again = store.pass(SystemTime::now(), &[]);
    assert!(!again.changed(), "{again:?}");
}

#[test]
fn a_family_with_only_deleted_checkouts_is_removed() {
    let mut store = Store::new();
    for root in [store.indexed("one"), store.indexed("two")] {
        std::fs::remove_dir_all(root).unwrap();
    }
    let report = store.pass(SystemTime::now(), &[]);
    assert_eq!((report.gone, report.removed_families), (2, 1), "{report:?}");
    assert!(!store.family_dir().exists());

    let root = store.indexed("three");
    assert!(store.holds(&root), "the family starts again");
}

#[test]
fn an_unused_checkout_goes_and_comes_back_from_its_sibling_with_the_same_answers() {
    let mut store = Store::new();
    let main = store.indexed("main");
    let worker = store.project("worker");
    write(
        &worker,
        "src/own.rs",
        "pub fn own() { crate::util::callee(); }\n",
    );
    store.bind(&worker).build().unwrap();
    let before = answers(&store.bind(&worker));
    assert!(before.1.contains("src/own.rs"), "{before:?}");

    let now = SystemTime::now() + 8 * DAY;
    let used = store.family();
    used.note_used(checkout_id(&main), now - DAY).unwrap();
    let report = store.pass(now, &[]);
    assert_eq!((report.gone, report.unused), (0, 1), "{report:?}");
    assert!(report.freed_bytes > 0, "{report:?}");
    assert!(!store.holds(&worker) && store.holds(&main));

    let worker = store.bind(&worker);
    assert!(worker.view().is_none(), "nothing is published for it");
    let built = worker.build().unwrap();
    assert_eq!(built.started_from_sibling, Some(1), "{built:?}");
    assert_eq!(answers(&worker), before);
}

#[test]
fn a_checkout_without_a_mark_counts_as_used_at_the_first_pass() {
    let mut store = Store::new();
    let root = store.indexed("main");
    // As a build that made no marks left it.
    std::fs::remove_dir_all(store.family_dir().join("used")).unwrap();
    let first = SystemTime::now() + 100 * DAY;
    for now in [first, first + 7 * DAY] {
        assert_eq!(retired(store.pass(now, &[])), 0);
        assert!(store.holds(&root));
    }
    let report = store.pass(first + 8 * DAY, &[]);
    assert_eq!((report.unused, report.removed_families), (1, 1));
}

#[test]
fn a_checkout_in_use_is_never_retired_and_counts_as_used() {
    let mut store = Store::new();
    let root = store.indexed("main");
    let later = SystemTime::now() + 300 * DAY;
    let in_use = [root.clone()];
    assert!(retired(store.pass(later, &in_use)) == 0);
    assert!(
        retired(store.pass(later + 6 * DAY, &[])) == 0,
        "its session ended six days ago"
    );
    // Not even when its folder cannot be found.
    std::fs::remove_dir_all(&root).unwrap();
    assert!(retired(store.pass(later + 300 * DAY, &in_use)) == 0);
    assert!(store.holds(&root));
}

#[test]
fn a_repository_in_an_open_folder_of_repositories_is_in_use() {
    let mut store = Store::new();
    let root = store.indexed("repositories/one");
    let folder = root.parent().unwrap().to_path_buf();
    let kind = crate::data_layer::bound_checkouts::note_root;
    kind(&canonicalize_normalized(&folder), RootKind::Repositories);
    // The state records the root as it was bound, so ask by that spelling.
    let canonical = canonicalize_normalized(&root);
    if canonical != root {
        let checkout = store.bind(&canonical);
        checkout.build().unwrap();
        assert!(checkout.view().is_some());
    }
    let later = SystemTime::now() + 300 * DAY;
    store.pass(later, &[folder]);
    assert!(store.holds(&canonical));
}

#[test]
fn binding_or_querying_a_checkout_that_never_changes_keeps_it() {
    let mut store = Store::new();
    let root = store.indexed("main");
    let now = SystemTime::now();
    let old = now - 30 * DAY;

    store.date_uses(old);
    let checkout = store.bind(&root);
    assert!(retired(store.pass(now, &[])) == 0, "it was bound");

    store.date_uses(old);
    checkout
        .used
        .0
        .store(0, std::sync::atomic::Ordering::Relaxed);
    assert!(checkout.view().is_some());
    assert!(retired(store.pass(now, &[])) == 0, "it was queried");

    store.date_uses(old);
    assert_eq!(store.pass(now, &[]).unused, 1);
}

#[test]
fn the_projects_own_setting_says_how_long_its_checkout_stays() {
    let mut store = Store::new();
    let root = store.indexed("main");
    let later = SystemTime::now() + 30 * DAY;
    let longer = |project: &Path| (project == root).then_some(60 * DAY);
    assert!(retired(store.pass_with(later, &[], &longer)) == 0);
    assert_eq!(store.pass(later, &[]).unused, 1);
}

#[test]
fn a_checkout_on_a_disconnected_disk_is_not_gone() {
    let mut store = Store::new();
    let root = store.indexed("volume/project");
    std::fs::remove_dir_all(store.dir.path().join("volume")).unwrap();
    assert_eq!(retired(store.pass(SystemTime::now(), &[])), 0);
    assert!(store.holds(&root));
}

#[test]
fn a_family_someone_writes_is_left_for_a_later_pass() {
    let mut store = Store::new();
    let main = store.indexed("main");
    let worker = store.indexed("worker");
    std::fs::remove_dir_all(&worker).unwrap();
    let other = store.family();
    let writer = other.try_write().unwrap().unwrap();
    let report = store.pass(SystemTime::now(), &[]);
    assert_eq!((report.busy, report.gone), (1, 0), "{report:?}");
    assert!(store.holds(&worker));
    drop(writer);
    assert_eq!(store.pass(SystemTime::now(), &[]).gone, 1);
    assert!(store.holds(&main));
}

#[test]
fn a_state_nobody_can_read_keeps_its_data() {
    let mut store = Store::new();
    let unused = store.indexed("unused");
    let unreadable = store.indexed("unreadable");
    let deleted = store.indexed("deleted");
    let state = store
        .family_dir()
        .join(format!("checkouts/{}", checkout_id(&unreadable)));
    let state = std::fs::read_dir(state).unwrap().next().unwrap().unwrap();
    let mut bytes = std::fs::read(state.path()).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(state.path(), &bytes).unwrap();
    std::fs::remove_dir_all(&unreadable).unwrap();
    std::fs::remove_dir_all(&deleted).unwrap();
    let (_, named) = store.segments();

    let report = store.pass(SystemTime::now() + 300 * DAY, &[]);
    assert_eq!((report.gone, report.unused), (1, 0), "{report:?}");
    assert!(store.holds(&unreadable) && store.holds(&unused));
    assert_eq!(std::fs::read(state.path()).unwrap(), bytes);
    assert_eq!(store.segments(), (named, named));
}

#[test]
fn a_family_a_newer_build_wrote_is_left_alone() {
    let mut store = Store::new();
    let root = store.indexed("main");
    std::fs::remove_dir_all(&root).unwrap();
    let newer = aft_store::segment::FORMAT_VERSION + 1;
    let segments = super::super::tests::set_segment_versions(&store.family_dir(), newer);
    let report = store.pass(SystemTime::now() + 300 * DAY, &[]);
    assert!(!report.changed(), "{report:?}");
    assert!(store.holds(&root));
    for (path, bytes) in segments {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn what_a_finished_reader_kept_goes_without_another_publication() {
    let mut store = Store::new();
    let root = store.indexed("main");
    let reader = store.family();
    let lease = reader.snapshot().unwrap();
    write(&root, "src/util.rs", "pub fn callee() { let _ = 1; }\n");
    store.bind(&root).build().unwrap();
    let (on_disk, named) = store.segments();
    assert!(on_disk > named, "the reader keeps the first generation");
    drop(lease);

    let report = store.pass(SystemTime::now(), &[]);
    assert!(report.freed_bytes > 0, "{report:?}");
    assert_eq!((report.gone, report.unused), (0, 0), "{report:?}");
    assert_eq!(store.segments(), (named, named));
}

#[test]
fn a_pass_is_bounded_and_the_next_goes_on_from_there() {
    let mut store = Store::new();
    let data = store.storage().join("data");
    let families = FAMILIES_PER_PASS + 3;
    for index in 0..families {
        let id = FamilyId::from_digest(Digest128::of(&index.to_le_bytes()));
        Family::open(&data.join(id.to_string()), id).unwrap();
    }
    std::fs::create_dir(data.join("not-a-family")).unwrap();
    assert!(
        !store.pass(SystemTime::now(), &[]).changed(),
        "a new folder may belong to a checkout's first build"
    );
    let later = SystemTime::now() + DAY;
    let request = UpkeepRequest {
        storage: &store.storage(),
        in_use: &[],
        keep_for: KEEP_FOR,
        project_keep_for: &|_| None,
        now: later,
    };
    let expired = store
        .upkeep
        .run_on(&store.layer, &request, Instant::now(), true, &mut None);
    assert_eq!(expired, UpkeepReport::default(), "its time was up");
    let first = store.pass(later, &[]);
    assert_eq!(first.removed_families, FAMILIES_PER_PASS, "{first:?}");
    let second = store.pass(later, &[]);
    assert_eq!(second.removed_families, 3, "{second:?}");
    assert!(data.join("not-a-family").exists());
}

#[test]
fn a_bound_checkout_that_was_retired_builds_again() {
    let store = Store::new();
    let root = store.indexed("main");
    let checkout = store.bind(&root);
    let before = answers(&checkout);
    assert!(!checkout.was_retired());
    let family = store.family();
    let mut session = family.try_write().unwrap().unwrap();
    let _ = session
        .publish(&Publication {
            retire_checkouts: vec![checkout_id(&root)],
            ..Publication::default()
        })
        .unwrap();
    drop(session);
    assert!(checkout.was_retired());
    assert_eq!(answers(&checkout), before, "it serves what it leased");
    checkout.build().unwrap();
    assert!(!checkout.was_retired() && store.holds(&root));
    assert_eq!(answers(&checkout), before);
}
