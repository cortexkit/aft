use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::data_layer::runtime::{hold_builds_for_test, DataCheckout, Fresh};

use super::{canonicalize_normalized, InspectInventory, SIBLING_WAIT_CAP_FOR_TEST};

fn git(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Inspect Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = canonicalize_normalized(temp.path());
    let a = root.join("a");
    let b = root.join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::write(a.join("file.ts"), "export const value = 1;\n").unwrap();
    git(&a, &["init", "-q"]);
    git(&a, &["add", "file.ts"]);
    git(&a, &["commit", "-qm", "fixture"]);
    git(
        &a,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            b.to_str().unwrap(),
            "HEAD",
        ],
    );
    (temp, a, b)
}

#[test]
fn a_first_build_without_a_sibling_does_not_wait_for_inventory() {
    let (temp, a, _) = fixture();
    let _hold = hold_builds_for_test(&a);
    let checkout = DataCheckout::open(&a, &temp.path().join("storage"), None).unwrap();
    assert!(checkout.first_text_building());
    assert!(InspectInventory::from_bound_checkout(
        &a,
        &checkout,
        Some(Instant::now() + Duration::from_secs(5)),
        || panic!("a build with no sibling must not enter the wait"),
    )
    .is_none());
}

#[test]
fn first_sibling_inventory_walks_if_the_view_times_out_and_uses_it_if_published() {
    let (temp, a, b) = fixture();
    let storage = temp.path().join("storage");
    let first = DataCheckout::open(&a, &storage, None).unwrap();
    assert!(matches!(
        first.fresh_view(Duration::from_secs(30)),
        Fresh::Ready(_)
    ));
    let hold = Cell::new(Some(hold_builds_for_test(&b)));
    let sibling = DataCheckout::open(&b, &storage, None).unwrap();
    assert!(sibling.may_publish_seeded_view());

    let entered = Cell::new(false);
    let inventory = InspectInventory::from_bound_checkout(
        &b,
        &sibling,
        Some(Instant::now() + Duration::from_millis(100)),
        || {
            entered.set(true);
            false
        },
    );
    assert!(entered.get());
    assert!(inventory.is_none(), "the inventory is not published");
    let walked = InspectInventory::collect(&b, || true);
    assert_eq!(walked.sources, [b.join("file.ts")]);

    // Drop the hold only once the census observes a candidate and starts
    // waiting; a census that did not wait would have to walk the folder.
    // The wait covers the sibling's build after the hold drops, which takes
    // several seconds on a slow hosted Windows runner, so lift the 1 s cap.
    SIBLING_WAIT_CAP_FOR_TEST.with(|cap| cap.set(Some(Duration::from_secs(30))));
    let inventory = InspectInventory::from_bound_checkout(
        &b,
        &sibling,
        Some(Instant::now() + Duration::from_secs(30)),
        || {
            drop(hold.take());
            false
        },
    )
    .expect("inventory from sibling publication instead of a walk");
    assert_eq!(inventory.sources, walked.sources);
}
