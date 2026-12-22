//! Files changed outside AFT, from the watcher's event to the index: whatever
//! a new index would hold, a running one must hold after the events.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, RwLock};

use aft_store::ids::{Digest128, FamilyId};

use super::checkout::{Checkout, DataLayer, PlaneStatus};
use super::ignore_rules::IgnoreInputSnapshot;
use crate::watcher_filter::{filter_watcher_raw_paths_for_test, WatcherFilterConfig};

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Project {
    _temp: tempfile::TempDir,
    root: std::path::PathBuf,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        for (path, text) in files {
            write(&root, path, text);
        }
        Self { _temp: temp, root }
    }

    fn index(&self) -> (tempfile::TempDir, Checkout) {
        let store = tempfile::tempdir().unwrap();
        let layer = Arc::new(DataLayer::new(8 << 20, 2));
        let family = FamilyId::from_digest(Digest128::of(b"outside changes"));
        let checkout = Checkout::bind(layer, store.path(), family, &self.root).unwrap();
        checkout.build().unwrap();
        assert_eq!(checkout.status().callgraph, PlaneStatus::Ready);
        (store, checkout)
    }

    /// The paths the watcher passes on of those it was told about.
    fn passes(&self, paths: &[&str]) -> Vec<String> {
        let config = WatcherFilterConfig::new(self.root.clone(), None);
        let rules = IgnoreInputSnapshot::collect(self.root.clone(), None).build_matcher();
        let filtered = filter_watcher_raw_paths_for_test(
            &config,
            &Arc::new(RwLock::new(rules)),
            paths.iter().map(|path| self.root.join(path)),
        );
        filtered
            .changed
            .iter()
            .filter_map(|path| path.strip_prefix(&self.root).ok())
            .map(|path| path.to_str().unwrap().replace('\\', "/"))
            .collect()
    }

    fn deliver(&self, checkout: &Checkout, paths: &[&str]) {
        let changes = self
            .passes(paths)
            .into_iter()
            .map(String::into_bytes)
            .collect::<Vec<_>>();
        checkout.record_paths(&changes).unwrap();
        checkout.refresh_callgraph().unwrap();
        assert_eq!(checkout.status().callgraph, PlaneStatus::Ready);
    }
}

/// Every member with its content.
fn members(checkout: &Checkout) -> BTreeSet<(String, String)> {
    let view = checkout.view().unwrap();
    view.current_state()
        .paths()
        .iter()
        .map(|record| {
            (
                String::from_utf8(record.path.clone()).unwrap(),
                format!("{:?} {:?} {:?}", record.kind, record.content, record.link),
            )
        })
        .collect()
}

/// Edits `path`, adds a file beside it, and compares with a new index.
fn assert_edit_and_addition_arrive(rules: &[(&str, &str)], path: &str) {
    let project = Project::new(rules);
    write(&project.root, path, "export function before() {}\n");
    let (_store, checkout) = project.index();
    let added = format!("{path}.added.ts");
    write(&project.root, path, "export function after() {}\n");
    write(&project.root, &added, "export function added() {}\n");
    project.deliver(&checkout, &[path, &added]);
    let (_cold_store, cold) = project.index();
    let expected = members(&cold);
    assert!(
        expected.iter().any(|(member, _)| *member == added),
        "the scan indexes {added}"
    );
    assert_eq!(members(&checkout), expected);
}

#[test]
fn edits_in_tracked_tool_folders_reach_the_index() {
    for path in [
        ".opencode/plugin/tool.ts",
        ".alfonso/notes/tool.ts",
        ".gsd/plan/tool.ts",
    ] {
        assert_edit_and_addition_arrive(&[], path);
    }
}

#[test]
fn ignored_files_in_tool_folders_stay_out() {
    let project = Project::new(&[(".gitignore", ".alfonso/worktrees/\n")]);
    write(&project.root, ".alfonso/worktrees/a/lib.ts", "one\n");
    write(
        &project.root,
        ".opencode/node_modules/zod/index.js",
        "one\n",
    );
    assert_eq!(
        project.passes(&[
            ".alfonso/worktrees/a/lib.ts",
            ".opencode/node_modules/zod/index.js",
        ]),
        Vec::<String>::new()
    );
}

const CALLER: &str = "import { sink } from './sink';\nexport function press() { sink(); }\n";

/// macOS and Windows open a file by either case of its name.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn a_rename_that_changes_only_letter_case_leaves_one_member() {
    let project = Project::new(&[
        ("sink.ts", "export function sink() {}\n"),
        ("Button.ts", CALLER),
        ("Parts/part.ts", "export function part() {}\n"),
    ]);
    let (_store, checkout) = project.index();
    std::fs::rename(
        project.root.join("Button.ts"),
        project.root.join("button.ts"),
    )
    .unwrap();
    std::fs::rename(project.root.join("Parts"), project.root.join("parts")).unwrap();
    // The watcher reports both names of a rename.
    project.deliver(&checkout, &["Button.ts", "button.ts", "Parts", "parts"]);
    let (_cold_store, cold) = project.index();
    assert_eq!(members(&checkout), members(&cold));
}

#[cfg(unix)]
#[test]
fn a_file_replaced_by_a_symlink_leaves_the_index() {
    let project = Project::new(&[
        ("sink.ts", "export function sink() {}\n"),
        ("app.ts", CALLER),
        ("other.ts", "export function other() {}\n"),
    ]);
    let (_store, checkout) = project.index();
    let link = project.root.join("link");
    std::os::unix::fs::symlink("other.ts", &link).unwrap();
    std::fs::rename(&link, project.root.join("app.ts")).unwrap();
    project.deliver(&checkout, &["link", "app.ts"]);
    let (_cold_store, cold) = project.index();
    assert_eq!(members(&checkout), members(&cold));
}
