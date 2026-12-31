use super::*;
use crate::family::{BuildScratch, Publication, ReclaimOutcome};
use crate::ids::FamilyId;
use std::path::Path;

fn family_id() -> FamilyId {
    FamilyId::from_digest(Digest128::of(b"upkeep"))
}

fn checkout(name: &str) -> CheckoutId {
    CheckoutId::from_digest(Digest128::of(name.as_bytes()))
}

fn open(dir: &Path) -> Family {
    Family::open(&dir.join("family"), family_id()).unwrap()
}

fn publish(family: &Family, names: &[&str], retire: &[&str]) -> Manifest {
    let mut session = family.try_write().unwrap().unwrap();
    let states = names
        .iter()
        .map(|name| {
            session
                .write_state(checkout(name), name.as_bytes())
                .unwrap()
        })
        .collect();
    let _ = session
        .publish(&Publication {
            states,
            retire_checkouts: retire.iter().map(|name| checkout(name)).collect(),
            ..Publication::default()
        })
        .unwrap();
    session.base().clone()
}

fn remove(family: &Family) -> Option<u64> {
    let mut session = family.try_write().unwrap().unwrap();
    session.reclaim().unwrap();
    session.remove_family(&["callers-file"]).unwrap()
}

#[test]
fn staged_segment_can_be_checked_but_no_snapshot_can_see_it() {
    let dir = tempfile::tempdir().unwrap();
    let family = open(dir.path());
    let mut writer = family.try_write().unwrap().unwrap();
    let pending = writer.create_segment().unwrap();
    let id = writer.finish_segment(pending).unwrap();
    let (staged, bytes) = writer
        .open_staged_segment(
            id,
            &[],
            std::sync::Arc::new(crate::cache::BlockCache::new(1 << 20)),
        )
        .unwrap();
    assert_eq!(staged.id(), id);
    assert!(bytes > 0);
    assert!(family.snapshot().unwrap().manifest().segment(id).is_none());
    drop(staged);
    drop(writer);
    assert!(!family.layout.tmp_segment(id).exists());
}

#[test]
fn a_mark_is_renewed_once_an_hour_and_never_older_than_the_publication() {
    let dir = tempfile::tempdir().unwrap();
    let family = open(dir.path());
    let manifest = publish(&family, &["main"], &[]);
    let state = *manifest.checkout(checkout("main")).unwrap();
    assert_eq!(family.last_used(&state), None, "nothing marked it yet");

    let start = SystemTime::now() + Duration::from_secs(24 * 3600);
    let at = |seconds: u64| start + Duration::from_secs(seconds);
    family.note_used(checkout("main"), start).unwrap();
    family.note_used(checkout("main"), at(3000)).unwrap();
    let marked = family.last_used(&state).unwrap();
    assert!(
        at(1).duration_since(marked).unwrap() < Duration::from_secs(2),
        "a mark younger than an hour stays"
    );
    family.note_used(checkout("main"), at(3700)).unwrap();
    assert!(family.last_used(&state).unwrap() > at(3600));
    // The clock was a day ahead and has been set right.
    let now = SystemTime::now();
    family.note_used(checkout("main"), now).unwrap();
    assert!(family.last_used(&state).unwrap() < at(0));

    // A build that makes no marks published after the last one.
    let mark = family.layout.used(checkout("main"));
    let old = now - Duration::from_secs(9 * 24 * 3600);
    let options = OpenOptions::new().write(true).open(mark).unwrap();
    options.set_modified(old).unwrap();
    let used = family.last_used(&state).unwrap();
    assert!(used > now - Duration::from_secs(3600), "{used:?}");
}

#[test]
fn only_old_marks_of_checkouts_the_family_no_longer_names_go() {
    let dir = tempfile::tempdir().unwrap();
    let family = open(dir.path());
    let manifest = publish(&family, &["main"], &[]);
    let now = SystemTime::now();
    let old = now - Duration::from_secs(9 * 24 * 3600);
    family.note_used(checkout("main"), old).unwrap();
    family.note_used(checkout("retired"), old).unwrap();
    family.note_used(checkout("building"), now).unwrap();
    family.forget_unnamed_used(&manifest, Duration::from_secs(7 * 24 * 3600), now);
    let marked = |name| family.layout.used(checkout(name)).exists();
    assert!(marked("main") && marked("building") && !marked("retired"));
}

#[test]
fn an_empty_family_is_removed_and_a_process_that_had_it_open_starts_it_again() {
    let dir = tempfile::tempdir().unwrap();
    let family = open(dir.path());
    let earlier = open(dir.path());
    publish(&family, &["main"], &[]);
    family
        .note_used(checkout("main"), SystemTime::now())
        .unwrap();
    assert_eq!(remove(&family), None, "a checkout is left");
    publish(&family, &[], &["main"]);
    assert!(remove(&family).is_some());
    assert!(!family.dir().exists());

    // `earlier` finds a family with no generation, and publishes the first.
    assert_eq!(earlier.snapshot().unwrap().generation().get(), 0);
    assert!(
        !earlier
            .has_manifest_above(crate::ids::Generation::EMPTY)
            .unwrap()
    );
    let manifest = publish(&earlier, &["main"], &[]);
    let other = open(dir.path());
    let snapshot = other.snapshot().unwrap();
    assert_eq!(snapshot.manifest(), &manifest);
    assert_eq!(
        snapshot.read_state(checkout("main")).unwrap().as_deref(),
        Some(b"main".as_slice())
    );

    // With the folder of every family missing too, as on a volume that is
    // not connected, nothing is made again.
    drop((snapshot, other));
    std::fs::remove_dir_all(dir.path()).unwrap();
    assert!(earlier.try_write().is_err());
    assert!(earlier.snapshot().is_err());
    assert!(!dir.path().exists());
}

#[test]
fn an_empty_family_someone_works_in_stays() {
    let dir = tempfile::tempdir().unwrap();
    let family = open(dir.path());
    publish(&family, &["main"], &[]);
    publish(&family, &[], &["main"]);

    let reader = open(dir.path());
    let lease = reader.snapshot().unwrap();
    assert_eq!(remove(&family), None, "a process reads it");
    drop((lease, reader));

    let build: BuildScratch<()> = family
        .try_write()
        .unwrap()
        .unwrap()
        .create_scratch(checkout("other"), |_| Ok(()))
        .unwrap();
    assert_eq!(remove(&family), None, "a process builds in it");
    build.remove().unwrap();
    drop(build);

    let unknown = family.dir().join("a-newer-builds-file");
    std::fs::write(&unknown, b"kept").unwrap();
    assert_eq!(remove(&family), None, "it holds a file nobody here knows");
    std::fs::remove_file(unknown).unwrap();

    std::fs::write(family.dir().join("callers-file"), b"goes with it").unwrap();
    let fill = family.dir().join("vector-fill.lock");
    let fill = std::fs::File::create(fill).unwrap();
    fill.lock().unwrap();
    assert_eq!(remove(&family), None, "a process fills its vectors");
    fill.unlock().unwrap();
    assert!(remove(&family).is_some());
    assert!(!family.dir().exists());
}

#[test]
fn dead_code_rollup_files_go_when_the_last_reader_of_the_empty_family_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let family = open(dir.path());
    publish(&family, &["main"], &[]);
    let dead_code = family.dir().join("dead-code");
    std::fs::create_dir(&dead_code).unwrap();
    let reader = open(dir.path());
    let lease = reader.snapshot().unwrap();
    publish(&family, &[], &["main"]);
    // A rollup may still be producing files from its leased checkout view.
    let graph = dead_code.join("base.dead-code");
    std::fs::write(&graph, b"rollup").unwrap();
    assert_eq!(remove(&family), None);
    assert_eq!(std::fs::read(&graph).unwrap(), b"rollup");
    drop((lease, reader));
    assert!(remove(&family).unwrap() >= b"rollup".len() as u64);
    assert!(!family.dir().exists());
}

#[test]
fn a_lock_on_a_removed_writer_lock_file_is_not_the_familys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("writer.lock");
    let before = std::fs::File::create(&path).unwrap();
    assert!(super::super::disk::names_open_file(&path, &before).unwrap());
    std::fs::remove_file(&path).unwrap();
    assert!(!super::super::disk::names_open_file(&path, &before).unwrap());
    let _other = std::fs::File::create(&path).unwrap();
    assert!(!super::super::disk::names_open_file(&path, &before).unwrap());
}

#[test]
fn a_reclamation_counts_the_bytes_it_gives_back() {
    let dir = tempfile::tempdir().unwrap();
    let family = open(dir.path());
    publish(&family, &["main"], &[]);
    let segments = family.layout.segments_dir();
    let kept = dir.path().join("kept.seg");
    std::fs::write(segments.join("70.seg"), [0; 7000]).unwrap();
    std::fs::write(segments.join("71.seg"), [0; 5000]).unwrap();
    // Another name still holds this one.
    std::fs::hard_link(segments.join("71.seg"), &kept).unwrap();
    let mut session = family.try_write().unwrap().unwrap();
    assert!(family.holds_older_generations(session.base()).unwrap());
    let report = session.reclaim().unwrap();
    assert_eq!(report.outcome, ReclaimOutcome::Complete);
    assert_eq!(report.removed_segments, 2);
    let expected = if cfg!(unix) { 7000 } else { 12000 };
    assert_eq!(report.freed_bytes, expected);
    assert!(!family.holds_older_generations(session.base()).unwrap());
}
