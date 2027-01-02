//! How long idle readers keep retired segments on disk while another
//! checkout of the repository keeps publishing.

use super::publication_fixture::wait_until;
use super::*;
use std::process::Command;

struct Worktrees {
    busy: Arc<DataCheckout>,
    idle: Arc<DataCheckout>,
    _sandbox: tempfile::TempDir,
}

fn worktrees() -> Worktrees {
    let sandbox = tempfile::tempdir().unwrap();
    let busy = sandbox.path().join("busy");
    let idle = sandbox.path().join("idle");
    let storage = sandbox.path().join("store");
    std::fs::create_dir(&busy).unwrap();
    let git = |args: &[&str]| {
        let result = Command::new("git")
            .args(["-c", "user.name=AFT Test"])
            .args(["-c", "user.email=aft@example.test"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&busy)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    git(&["init"]);
    git(&["commit", "--allow-empty", "-m", "Initial commit"]);
    git(&["worktree", "add", "--detach", idle.to_str().unwrap()]);
    let open = |root: &Path, content: &str| {
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("lib.rs"), content).unwrap();
        let handle = DataCheckout::open_with_periods(
            &root,
            &storage,
            None,
            Planes::ALL,
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .unwrap();
        assert!(matches!(
            handle.fresh_view(Duration::from_secs(60)),
            Fresh::Ready(_)
        ));
        wait_until(|| !handle.work.running());
        handle.quiet_for_test().use_manual_clock_for_test();
        handle.work.settle_for_test().use_manual_clock_for_test();
        handle
    };
    let busy = open(&busy, "pub fn publisher() {}\n");
    let idle = open(&idle, "pub fn original() {}\n");
    assert_eq!(busy.checkout().family_dir(), idle.checkout().family_dir());
    Worktrees {
        busy,
        idle,
        _sandbox: sandbox,
    }
}

/// Gives `handle` a meaning search that has read the store once.
fn read_meaning(handle: &DataCheckout) -> Arc<VectorPlane> {
    let config = crate::config::SemanticBackendConfig::default();
    handle.configure_meaning_without_fill_for_test(Some(&config));
    assert!(handle
        .work
        .meaning
        .probe_plane_for_test(&handle.work.checkout, || {}));
    let plane = handle.work.meaning.plane_for_test();
    plane.refresh().unwrap();
    plane
}

/// Publishes an edit and folds it: two generations, each of which retires a
/// segment only this checkout read.
fn publish_and_fold(busy: &DataCheckout, revision: usize) {
    std::fs::write(
        busy.root().join("lib.rs"),
        format!("pub fn publisher_{revision}() {{}}\n"),
    )
    .unwrap();
    let checkout = busy.checkout();
    checkout.record_paths(&[b"lib.rs".to_vec()]).unwrap();
    checkout.refresh_callgraph().unwrap();
    assert!(checkout.publish_changes().unwrap().is_some());
    assert!(matches!(checkout.fold().unwrap(), Folded::Done(_)));
}

/// Deletes what no reader needs, and returns how many segments the newest
/// generation names and how many files are left.
fn segments_after_reclaim(checkout: &Checkout) -> (usize, usize) {
    let family = checkout.vector_parts().family;
    family.try_write().unwrap().unwrap().reclaim().unwrap();
    let named = family.snapshot().unwrap().manifest().segments().len();
    let on_disk = std::fs::read_dir(family.dir().join("segments"))
        .unwrap()
        .count();
    (named, on_disk)
}

fn far_behind() -> usize {
    usize::try_from(FAR_BEHIND).unwrap()
}

#[test]
fn an_idle_reader_pins_a_bounded_number_of_retired_segments() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Reader {
        Head,
        WorkerRoutesOnly,
        MeaningSearch,
        PublishersMeaningSearch,
    }
    for reader in [
        Reader::Head,
        Reader::WorkerRoutesOnly,
        Reader::MeaningSearch,
        Reader::PublishersMeaningSearch,
    ] {
        let family = worktrees();
        let (busy, idle) = (&family.busy, &family.idle);
        let plane = match reader {
            Reader::Head => None,
            Reader::WorkerRoutesOnly => {
                idle.set_background_refresh(false);
                None
            }
            Reader::MeaningSearch => Some(read_meaning(idle)),
            Reader::PublishersMeaningSearch => Some(read_meaning(busy)),
        };
        let newest = || {
            busy.checkout()
                .vector_parts()
                .family
                .newest_generation()
                .unwrap()
        };
        let mut moves = 0;
        let mut before = 0;
        for revision in 0..20 {
            publish_and_fold(busy, revision);
            let behind = plane.as_ref().map_or_else(
                || idle.checkout().generations_behind(newest()),
                |plane| plane.generations_behind(newest()),
            );
            assert!(behind < FAR_BEHIND, "{reader:?} fell {behind} behind");
            moves += usize::from(behind <= before && revision > 0);
            before = behind;
        }
        let (named, on_disk) = segments_after_reclaim(busy.checkout());
        if reader == Reader::Head {
            assert_eq!(on_disk, named, "{reader:?}");
        } else {
            // 40 generations, so a reader moves at most twice.
            assert!((1..=2).contains(&moves), "{reader:?} moved {moves} times");
            assert!(
                on_disk <= named + far_behind(),
                "{reader:?}: {on_disk} files for {named} segments"
            );
        }
        let view = idle.view().unwrap();
        let query = aft_store::text::plan_pattern("original", false).unwrap();
        let found = view
            .text_candidates(&query, aft_store::text::Scope::All)
            .unwrap();
        assert_eq!(found, [b"lib.rs".to_vec()], "{reader:?}");
        assert!(view.callgraph_has_file("lib.rs"));
    }
}

#[test]
fn a_checkout_that_only_publishes_vectors_moves_its_own_index_forward() {
    use aft_store::family::Publication;
    use aft_store::vector::{ModelIdentity, TextDigest, VectorSectionsBuilder};

    let family = worktrees();
    let checkout = family.busy.checkout();
    for round in 0..2 * far_behind() {
        checkout
            .disk_write_attempt(WriteClass::Large, |attempt| {
                let mut vectors = VectorSectionsBuilder::new(ModelIdentity {
                    name: "fixture".into(),
                    revision: "1".into(),
                    dimensions: 2,
                    normalized: false,
                    text_template: 1,
                    chunk_template: 1,
                })
                .map_err(DataError::store)?;
                vectors
                    .add_vector(TextDigest::of(&round.to_le_bytes()), &[1.0, 0.0])
                    .map_err(DataError::store)?;
                let family = checkout.vector_parts().family;
                let mut session = family.try_write().map_err(DataError::store)?.unwrap();
                let mut pending = session.create_segment().map_err(DataError::store)?;
                vectors.write(pending.writer()).map_err(DataError::store)?;
                let segment = session.finish_segment(pending).map_err(DataError::store)?;
                attempt.publish(
                    &mut session,
                    &Publication {
                        add_segments: vec![segment],
                        ..Publication::default()
                    },
                )
            })
            .unwrap();
        let newest = checkout.vector_parts().family.newest_generation().unwrap();
        assert!(checkout.generations_behind(newest) < FAR_BEHIND);
    }
}

#[test]
fn upkeep_moves_idle_readers_and_reclaims_what_they_kept_after_the_last_publication() {
    use crate::data_layer::checkout::{StorageUpkeep, UpkeepRequest};

    let family = worktrees();
    let (busy, idle) = (&family.busy, &family.idle);
    // Neither a checkout only workers bind nor a meaning search follows
    // publications until it is far behind.
    idle.set_background_refresh(false);
    let plane = read_meaning(busy);
    for revision in 0..3 {
        publish_and_fold(busy, revision);
    }
    let (named, on_disk) = segments_after_reclaim(busy.checkout());
    assert!(on_disk > named, "the idle readers keep {on_disk} segments");

    StorageUpkeep::default().run(&UpkeepRequest {
        storage: &family._sandbox.path().join("store"),
        in_use: &[],
        keep_for: Duration::from_secs(3600),
        project_keep_for: &|_| None,
        now: std::time::SystemTime::now(),
    });
    let dir = busy.checkout().family_dir().join("segments");
    let left = std::fs::read_dir(dir).unwrap().count();
    assert_eq!(left, named);
    let newest = busy
        .checkout()
        .vector_parts()
        .family
        .newest_generation()
        .unwrap();
    assert_eq!(plane.generations_behind(newest), 0);
    let view = idle.view().unwrap();
    let query = aft_store::text::plan_pattern("original", false).unwrap();
    let found = view
        .text_candidates(&query, aft_store::text::Scope::All)
        .unwrap();
    assert_eq!(found, [b"lib.rs".to_vec()]);
}

/// A folder gets another family when its history is deepened or replaced. The
/// family it had before names the same checkout, and nobody reads it. Without
/// an opened index, nothing says which family the folder has, so it stays.
#[test]
fn upkeep_gives_back_only_the_family_that_an_opened_folder_left() {
    use crate::data_layer::checkout::{Checkout, StorageUpkeep, UpkeepRequest};
    use aft_store::ids::{CheckoutId, FamilyId};

    let family = worktrees();
    let busy = &family.busy;
    let storage = family._sandbox.path().join("store");
    let unopened = family._sandbox.path().join("unopened");
    std::fs::create_dir(&unopened).unwrap();
    std::fs::write(unopened.join("lib.rs"), "pub fn waiting() {}\n").unwrap();
    let unopened = unopened.canonicalize().unwrap();
    let id = CheckoutId::from_digest(Digest128::of(busy.root().as_os_str().as_encoded_bytes()));
    let build = |root: &Path, name: &[u8]| {
        let id = FamilyId::from_digest(Digest128::of(name));
        let dir = storage.join("data").join(id.digest().to_string());
        let checkout = Checkout::bind(crate::data_layer::runtime::layer(), &dir, id, root);
        checkout.unwrap().build().unwrap();
        dir
    };
    let left = build(busy.root(), b"the family before");
    let waiting = build(&unopened, b"the family of a folder without an opened index");
    let store = busy.checkout().vector_parts().family;
    assert!(left.is_dir() && waiting.is_dir() && store.has_publication(id));

    let now = std::time::SystemTime::now();
    let ms = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    // The last pass was just now, so unused indexes may go.
    std::fs::write(
        storage.join(".aft-index_storage-clock"),
        format!("{ms} 0\n"),
    )
    .unwrap();
    let in_use = [busy.root().to_path_buf(), unopened];
    let pass = |hours: u64, in_use: &[PathBuf]| {
        let now = now + Duration::from_secs(hours * 3600);
        StorageUpkeep::default().run(&UpkeepRequest {
            storage: &storage,
            in_use,
            keep_for: Duration::from_secs(3600),
            project_keep_for: &|_| None,
            now,
        })
    };
    let report = pass(0, &in_use);
    assert_eq!((report.unused, left.is_dir()), (0, true), "{report:?}");
    let report = pass(3, &in_use);
    assert_eq!(
        (report.unused, report.removed_families),
        (1, 1),
        "{report:?}"
    );
    assert!(!left.exists() && waiting.is_dir() && store.has_publication(id));

    // That pass renewed the mark: without a session it stays for `keep_for`.
    let report = pass(3, &in_use[..1]);
    assert_eq!((report.unused, waiting.is_dir()), (0, true), "{report:?}");

    // The opened folder's path leads to the other folder now. That does not
    // say which family the other folder has.
    #[cfg(unix)]
    {
        std::fs::rename(&in_use[0], in_use[0].with_extension("moved")).unwrap();
        std::os::unix::fs::symlink(&in_use[1], &in_use[0]).unwrap();
        let report = pass(6, &in_use);
        assert_eq!((report.unused, waiting.is_dir()), (0, true), "{report:?}");
    }
}

#[test]
fn changes_of_a_checkout_retired_while_bound_are_built_and_published() {
    let family = worktrees();
    let busy = &family.busy;
    let store = busy.checkout().vector_parts().family;
    let id = aft_store::ids::CheckoutId::from_digest(Digest128::of(
        busy.root().as_os_str().as_encoded_bytes(),
    ));
    assert!(store.has_publication(id));
    let _ = store
        .try_write()
        .unwrap()
        .unwrap()
        .publish(&aft_store::family::Publication {
            retire_checkouts: vec![id],
            ..Default::default()
        })
        .unwrap();
    std::fs::write(busy.root().join("lib.rs"), "pub fn edited() {}\n").unwrap();
    busy.checkout().record_paths(&[b"lib.rs".to_vec()]).unwrap();
    busy.checkout().refresh_callgraph().unwrap();
    assert!(busy.work.maybe_publish(Publish::Always, true));
    wait_until(|| !busy.work.running());
    assert!(store.has_publication(id));
    assert_eq!(busy.checkout().changed_paths(), 0);
}
