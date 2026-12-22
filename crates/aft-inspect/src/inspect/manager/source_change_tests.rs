//! A cached answer must follow its files: an edit during a scan, an edit that
//! restores the old modification time, and a file that is gone.

use super::super::oxc_engine::CROSS_FILE_ANALYSIS_HOOK;
use super::*;
use crate::config::Config;
use crate::parser::SymbolCache;
use std::sync::RwLock;

const UTIL: &str = "export function live() {}\nexport function unused() {}\n";
const APP: &str = "import { live } from './util';\nlive();\n";

struct Project {
    _dir: tempfile::TempDir,
    snapshot: InspectSnapshot,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(dir.path());
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-cache/inspect"),
            Arc::new(Config {
                project_root: Some(root.clone()),
                ..Config::default()
            }),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let project = Self {
            _dir: dir,
            snapshot,
        };
        for (file, text) in files {
            project.write(file, text);
        }
        project
    }

    fn write(&self, file: &str, text: impl AsRef<[u8]>) {
        write(&self.snapshot.project_root, file, text.as_ref(), 1);
    }

    /// Replaces `file` after the next scan on this thread has read its files
    /// and before it stores what it found.
    fn write_during_next_scan(&self, file: &'static str, text: &'static str) {
        let root = self.snapshot.project_root.clone();
        CROSS_FILE_ANALYSIS_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || write(&root, file, text.as_bytes(), 2)));
        });
    }

    /// A new manager each time, as after a restart: only the cache on disk
    /// carries over from the previous run.
    fn run(&self, category: InspectCategory) -> Value {
        run(&self.snapshot, category)
    }

    fn run_without_cache(&self, category: InspectCategory) -> Value {
        let cache = tempfile::tempdir().unwrap();
        let mut snapshot = self.snapshot.clone();
        snapshot.inspect_dir = cache.path().join("inspect");
        run(&snapshot, category)
    }

    fn assert_cache_agrees(&self, category: InspectCategory, count: u64) {
        let cold = self.run_without_cache(category);
        assert_eq!(cold["count"], count, "{cold:#}");
        assert_eq!(cold["complete"], true, "{cold:#}");
        let warm = self.run(category);
        assert_eq!(warm["count"], cold["count"], "{warm:#}");
        assert_eq!(warm["complete"], cold["complete"], "{warm:#}");
    }
}

fn write(root: &Path, file: &str, text: &[u8], mtime: i64) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    let mtime = filetime::FileTime::from_unix_time(1_700_000_000 + mtime, 0);
    filetime::set_file_mtime(&path, mtime).unwrap();
}

fn run(snapshot: &InspectSnapshot, category: InspectCategory) -> Value {
    InspectManager::new()
        .tier2_run_with_reuse_result(snapshot.clone(), category, None)
        .outcome
        .unwrap()
        .aggregate
}

#[test]
fn import_added_during_a_scan_keeps_its_export_used() {
    let project = Project::new(&[("src/util.ts", UTIL), ("src/app.ts", "export {};\n")]);
    project.write_during_next_scan("src/app.ts", APP);
    let during = project.run(InspectCategory::UnusedExports);
    assert_eq!(during["count"], 2, "{during:#}");
    project.assert_cache_agrees(InspectCategory::UnusedExports, 1);
}

#[test]
fn cycle_added_during_a_scan_is_found_by_the_next_run() {
    let project = Project::new(&[
        (
            "src/b.ts",
            "import { a } from './a';\nexport const b = a;\n",
        ),
        ("src/a.ts", "export const a = 1;\n"),
    ]);
    project.write_during_next_scan(
        "src/a.ts",
        "import { b } from './b';\nexport const a = () => b;\n",
    );
    let during = project.run(InspectCategory::Cycles);
    assert_eq!(during["count"], 0, "{during:#}");
    project.assert_cache_agrees(InspectCategory::Cycles, 1);
}

fn read_a_file_made_readable_during_a_scan(category: InspectCategory) {
    let project = Project::new(&[("src/util.ts", UTIL)]);
    project.write("src/app.ts", b"// \xff\n");
    project.write_during_next_scan("src/app.ts", APP);
    let during = project.run(category);
    assert_eq!(during["complete"], false, "{during:#}");
    let count = u64::from(category == InspectCategory::UnusedExports);
    project.assert_cache_agrees(category, count);
}

#[test]
fn unused_exports_read_a_file_made_readable_during_a_scan() {
    read_a_file_made_readable_during_a_scan(InspectCategory::UnusedExports);
}

#[test]
fn cycles_read_a_file_made_readable_during_a_scan() {
    read_a_file_made_readable_during_a_scan(InspectCategory::Cycles);
}

/// Windows records no change time, so this edit stays unseen there.
#[cfg(unix)]
#[test]
fn edit_that_keeps_size_and_modification_time_is_seen() {
    let project = Project::new(&[("src/util.ts", UTIL)]);
    project.write("src/app.ts", APP.replace("live();", "noop();"));
    let before = project.run(InspectCategory::UnusedExports);
    assert_eq!(before["count"], 2, "{before:#}");
    project.write("src/app.ts", APP);
    project.assert_cache_agrees(InspectCategory::UnusedExports, 1);
}
