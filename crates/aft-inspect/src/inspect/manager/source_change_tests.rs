//! A cached answer must follow its files: an edit during a scan, an edit that
//! restores the old modification time, and a file that is gone.

use super::super::oxc_engine::CROSS_FILE_ANALYSIS_HOOK;
use super::super::scanners::source_text::{break_during_next_read, replace_after_next_read};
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

/// The file changes right after its text was read, before the scan records which
/// state of the file that text came from.
#[test]
fn edit_right_after_a_file_was_read_is_seen_by_the_next_run() {
    let app = |project: &Project| project.snapshot.project_root.join("src/app.ts");
    let project = Project::new(&[("src/util.ts", UTIL), ("src/app.ts", "export {};\n")]);
    replace_after_next_read(&app(&project), APP);
    let during = project.run(InspectCategory::UnusedExports);
    assert_eq!(during["count"], 2, "{during:#}");
    project.assert_cache_agrees(InspectCategory::UnusedExports, 1);

    let project = Project::new(&[
        ("src/util.ts", "import './app';\nexport const util = 1;\n"),
        ("src/app.ts", "export {};\n"),
    ]);
    replace_after_next_read(&app(&project), "import './util';\nexport {};\n");
    let during = project.run(InspectCategory::Cycles);
    assert_eq!(during["count"], 0, "{during:#}");
    project.assert_cache_agrees(InspectCategory::Cycles, 1);
}

#[test]
fn file_broken_only_while_it_was_read_is_read_again() {
    let oversized = oversized_app().into_bytes();
    for category in [InspectCategory::UnusedExports, InspectCategory::Cycles] {
        for broken in [oversized.clone(), vec![0xff]] {
            let project = Project::new(&[("src/util.ts", UTIL), ("src/app.ts", APP)]);
            let app = project.snapshot.project_root.join("src/app.ts");
            break_during_next_read(&app, broken);
            let during = project.run(category);
            assert_eq!(during["complete"], false, "{during:#}");
            let unused = category == InspectCategory::UnusedExports;
            project.assert_cache_agrees(category, u64::from(unused));
        }
    }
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

/// A hand-written importer over the 4 MiB limit: until it is gone, any export
/// may be in use.
fn oversized_app() -> String {
    super::super::scanners::source_text::handwritten_graph_source_for_test(5 * 1024 * 1024, APP)
}

fn end_the_gap_with_the_oversized_file(category: InspectCategory) {
    let ways: [(&str, fn(&Project)); 3] = [
        ("deleted", |project| {
            std::fs::remove_file(project.snapshot.project_root.join("src/app.ts")).unwrap();
        }),
        ("ignored", |project| {
            project.write(".aftignore", "src/app.ts\n");
        }),
        ("replaced by a generated file", |project| {
            project.write("src/app.ts", "// @generated\nexport {};\n");
        }),
    ];
    for (way, remove) in ways {
        eprintln!("{category}: {way}");
        let project = Project::new(&[("src/util.ts", UTIL), ("src/app.ts", &oversized_app())]);
        let before = project.run(category);
        assert_eq!(before["complete"], false, "{before:#}");
        remove(&project);
        let unused = category == InspectCategory::UnusedExports;
        project.assert_cache_agrees(category, if unused { 2 } else { 0 });
    }
}

#[test]
fn unused_exports_end_the_gap_with_the_oversized_file() {
    end_the_gap_with_the_oversized_file(InspectCategory::UnusedExports);
}

#[test]
fn cycles_end_the_gap_with_the_oversized_file() {
    end_the_gap_with_the_oversized_file(InspectCategory::Cycles);
}

/// Version 44 wrote the skipped files of a whole scan into every entry.
fn repair_a_cache_with_a_copied_gap(category: InspectCategory) {
    let project = Project::new(&[("src/util.ts", UTIL), ("src/app.ts", &oversized_app())]);
    project.run(category);
    let snapshot = &project.snapshot;
    let cache =
        InspectCache::open(snapshot.inspect_dir.clone(), snapshot.project_root.clone()).unwrap();
    let path = cache.sqlite_path().to_path_buf();
    drop(cache);
    let old = rusqlite::Connection::open(path).unwrap();
    // Rows are keyed by the path in the platform's own spelling.
    let util = Path::new("src").join("util.ts").display().to_string();
    let copied = r#"[{"file":"src/app.ts","reason":"over the 4 MiB size limit"}]"#;
    let changed = old
        .execute(
            "UPDATE tier2_contributions SET contribution = \
             CAST(json_set(CAST(contribution AS TEXT), '$.skipped_files', json(?1)) AS BLOB) \
             WHERE file_path = ?2",
            [copied, &util],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let changed = old
        .execute(
            "UPDATE tier2_meta SET last_full_run = 44 WHERE category = '__cache_version__'",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(old);
    std::fs::remove_file(snapshot.project_root.join("src/app.ts")).unwrap();
    let unused = category == InspectCategory::UnusedExports;
    project.assert_cache_agrees(category, if unused { 2 } else { 0 });
}

#[test]
fn unused_exports_repair_a_cache_with_a_copied_gap() {
    repair_a_cache_with_a_copied_gap(InspectCategory::UnusedExports);
}

#[test]
fn cycles_repair_a_cache_with_a_copied_gap() {
    repair_a_cache_with_a_copied_gap(InspectCategory::Cycles);
}

#[cfg(unix)]
#[test]
fn only_the_link_out_of_the_project_carries_its_gap() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("app.ts"), APP).unwrap();
    for category in [InspectCategory::UnusedExports, InspectCategory::Cycles] {
        let project = Project::new(&[("src/util.ts", UTIL)]);
        let root = &project.snapshot.project_root;
        let link = root.join("src/link.ts");
        std::os::unix::fs::symlink(outside.path().join("app.ts"), &link).unwrap();
        let manager = InspectManager::new();
        let mut job = manager.tier2_reuse_job(project.snapshot.clone(), category, None);
        job.scope_files = vec![root.join("src/util.ts"), link.clone()];
        let oxc = manager
            .oxc_result_for_scan(&job, &job.scope_files, &[])
            .unwrap();
        let scan = manager
            .scan_with_file_progress(&job, oxc.as_ref())
            .outcome
            .unwrap();
        assert_eq!(scan.aggregate["complete"], false, "{:#}", scan.aggregate);

        let with_link = roll_up_tier2_contributions(&job, &scan.contributions);
        assert_eq!(with_link["complete"], false, "{with_link:#}");
        assert_eq!(with_link["skipped_files"], scan.aggregate["skipped_files"]);
        let (gone, kept): (Vec<_>, Vec<_>) = scan
            .contributions
            .into_iter()
            .partition(|contribution| contribution.file_path == link);
        assert_eq!((gone.len(), kept.len()), (1, 1));
        let without_link = roll_up_tier2_contributions(&job, &kept);
        assert_eq!(without_link["complete"], true, "{without_link:#}");
    }
}

/// Both files are the same size and neither is hashed, but only the oversized
/// one leaves a gap.
#[test]
fn oversized_and_generated_files_of_one_size_get_their_own_answers() {
    let oversized = oversized_app();
    let generated = super::super::scanners::source_text::handwritten_graph_source_for_test(
        oversized.len(),
        "// @generated\n",
    );
    let category = InspectCategory::UnusedExports;
    for (before, after, complete) in [
        (&oversized, &generated, true),
        (&generated, &oversized, false),
    ] {
        let project = Project::new(&[("src/util.ts", UTIL), ("src/app.ts", before)]);
        let first = project.run(category);
        assert_eq!(first["complete"], !complete, "{first:#}");
        // A new modification time, which is all Windows can tell them apart by.
        let root = &project.snapshot.project_root;
        write(root, "src/app.ts", after.as_bytes(), 2);
        let cold = project.run_without_cache(category);
        assert_eq!(cold["complete"], complete, "{cold:#}");
        let warm = project.run(category);
        assert_eq!(warm["complete"], cold["complete"], "{warm:#}");
        assert_eq!(warm["count"], cold["count"], "{warm:#}");
    }
}
