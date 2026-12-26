//! An opt-in probe for the undo snapshot an edit takes before it runs.
//!
//! It is `#[ignore]`d because the numbers depend on the machine. Run it with:
//!
//! ```text
//! cargo test -p aft-tools --lib -- --ignored --nocapture latency_probe_tests
//! ```
//!
//! The recorded results live in
//! `.cortexkit/internal-docs/investigations/edit-translate-latency.md`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SAMPLES: usize = 50;

fn root(name: &str) -> PathBuf {
    let root = PathBuf::from(crate::test_support::manifest_dir())
        .join("target")
        .join("edit-translate-probe")
        .join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create probe root");
    root
}

fn fixture_file(root: &Path, name: &str, lines: usize, token: &str) -> PathBuf {
    let path = root.join(name);
    let mut body = String::new();
    for index in 0..lines {
        if index % 40 == 7 {
            body.push_str(&format!("const VALUE_{index} = \"{token}\";\n"));
        } else {
            body.push_str(&format!(
                "export function fn_{index}() {{\n  return {index};\n}}\n"
            ));
        }
    }
    std::fs::write(&path, body).expect("write fixture");
    path
}

fn pair(mut samples: Vec<Duration>) -> (f64, f64) {
    samples.sort_unstable();
    let p50 = samples[samples.len() / 2].as_secs_f64() * 1000.0;
    let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)].as_secs_f64() * 1000.0;
    (p50, p95)
}

/// A store rooted at `root/backups`, the layout the daemon uses. Each timing
/// sample gets its own store so an earlier sample's history cannot carry into
/// the depth a later one starts from.
fn backup_store(root: &Path) -> crate::backup::BackupStore {
    std::fs::create_dir_all(root).expect("create store root");
    let mut store = aft_engine::test_bridge::search_misc::backup::new_for_test();
    // The production layout: one storage directory holding per-session stacks.
    store.set_storage_dir(root.join("backups"));
    store.set_db_project_key("edit-translate-probe".to_string());
    store
}

/// Time `SAMPLES` snapshots of one file, each starting from the same stack
/// depth. Every sample gets a fresh store and session prepared to `depth`
/// entries outside the timed section, because `BackupStore` appends to the
/// per-file stack: reusing one store would carry the previous samples' history
/// forward and the 50 calls alone would reach the undo depth cap.
fn snapshot_samples(root: &Path, fixture: &Path, label: &str, depth: usize) -> f64 {
    let mut samples = Vec::new();
    for _ in 0..SAMPLES {
        let store_root = root.join(format!("store-{label}-{}", samples.len()));
        let mut store = backup_store(&store_root);
        let session = "probe-session";
        for index in 0..depth {
            store
                .snapshot_with_op(session, fixture, &format!("warm {index}"), None)
                .expect("warm snapshot");
        }
        let started = Instant::now();
        store
            .snapshot_with_op(session, fixture, "probe", None)
            .expect("snapshot");
        samples.push(started.elapsed());
        // Only the undo history is thrown away; the file under test lives in
        // the parent fixture directory.
        let _ = std::fs::remove_dir_all(&store_root);
    }
    pair(samples).0
}

#[test]
#[ignore = "timing probe; run with --ignored --nocapture"]
fn backup_snapshot_cost_probe() {
    let root = root("backup");
    let file = fixture_file(&root, "big.ts", 2000, "TOKEN_A");
    let five_files: Vec<PathBuf> = (0..5)
        .map(|index| fixture_file(&root, &format!("five_{index}.ts"), 2000, "TOKEN_A"))
        .collect();
    let empty = snapshot_samples(&root, &file, "empty", 0);
    println!("first snapshot of a 2,000-line file: p50 {empty:.3} ms");
    let warm = snapshot_samples(&root, &file, "three", 3);
    println!("snapshot on a stack of 3 entries:     p50 {warm:.3} ms");
    let deep = snapshot_samples(&root, &file, "ten", 10);
    println!("snapshot on a stack of 10 entries:    p50 {deep:.3} ms");

    let mut batch = Vec::new();
    for sample in 0..SAMPLES {
        let store_root = root.join(format!("store-batch-{sample}"));
        let mut store = backup_store(&store_root);
        let started = Instant::now();
        for path in &five_files {
            store
                .snapshot_with_op("probe-session", path, "batch", Some("probe-op"))
                .expect("batch snapshot");
        }
        batch.push(started.elapsed());
        let _ = std::fs::remove_dir_all(&store_root);
    }
    let batch_p50 = pair(batch).0;
    println!(
        "five files in one operation:          p50 {batch_p50:.3} ms (per file {:.3} ms)",
        batch_p50 / 5.0
    );
}
