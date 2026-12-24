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
                String::from_utf8(record.path.to_vec()).unwrap(),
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

#[test]
fn a_gitignore_exception_beats_the_repository_exclude_file() {
    assert_edit_and_addition_arrive(
        &[
            (".git/info/exclude", "*.ts\n"),
            (".gitignore", "!lib.ts*\n"),
        ],
        "lib.ts",
    );
}

#[test]
fn a_dot_ignore_file_readmits_a_gitignored_folder() {
    assert_edit_and_addition_arrive(
        &[(".gitignore", "generated/\n"), (".ignore", "!generated/\n")],
        "generated/api.ts",
    );
}

#[test]
fn the_root_aftignore_readmits_a_folder_a_nested_gitignore_leaves_out() {
    assert_edit_and_addition_arrive(
        &[
            ("pkg/.gitignore", "generated/\n"),
            (".aftignore", "!generated/\n"),
        ],
        "pkg/generated/api.ts",
    );
}

#[test]
fn a_nested_repository_follows_its_own_git_rules() {
    // A submodule's checkout holds a `.git` file.
    let submodule = ("vendor/dep/.git", "gitdir: ../../.git/modules/dep\n");
    assert_edit_and_addition_arrive(
        &[(".gitignore", "lib/\n"), submodule],
        "vendor/dep/lib/api.ts",
    );
    let project = Project::new(&[
        (".gitignore", "lib/\n"),
        (".aftignore", "secret/\n"),
        ("vendor/dep/.gitignore", "own/\n"),
        submodule,
    ]);
    for path in [
        "lib/api.ts",
        "vendor/dep/own/a.ts",
        "vendor/dep/secret/a.ts",
        "vendor/dep/lib/a.ts",
    ] {
        write(&project.root, path, "one\n");
    }
    assert_eq!(
        project.passes(&[
            "lib/api.ts",
            "vendor/dep/own/a.ts",
            "vendor/dep/secret/a.ts",
            "vendor/dep/lib/a.ts",
        ]),
        ["vendor/dep/lib/a.ts"],
        "only .aftignore and .ignore files reach into a nested repository"
    );
}

#[test]
fn a_file_named_like_a_build_folder_is_not_mistaken_for_one() {
    let project = Project::new(&[("scripts/target", "echo one\n")]);
    let (_store, checkout) = project.index();
    write(&project.root, "scripts/target", "echo two\n");
    project.deliver(&checkout, &["scripts/target"]);
    let (_cold_store, cold) = project.index();
    assert_eq!(members(&checkout), members(&cold));
    std::fs::remove_file(project.root.join("scripts/target")).unwrap();
    std::fs::create_dir_all(project.root.join("scripts/target/debug")).unwrap();
    write(&project.root, "scripts/target/debug/out.ts", "one\n");
    assert_eq!(
        project.passes(&["scripts/target", "scripts/target/debug/out.ts"]),
        Vec::<String>::new()
    );
}

/// The rules can change after the index was built. Until the index follows,
/// it still answers from the file, so it must hear of the file's changes.
#[test]
fn a_path_the_served_index_holds_is_never_dropped() {
    let fixture = super::runtime::publication_fixture::PublicationFixture::new(
        std::time::Duration::from_secs(60),
        std::time::Duration::from_secs(60),
    );
    let root = fixture.root();
    let mut rules = ignore::gitignore::GitignoreBuilder::new(root);
    rules.add_line(None, "src/").unwrap();
    let matcher = Arc::new(RwLock::new(Some(Arc::new(rules.build().unwrap().into()))));
    write(root, "src/new.rs", "pub fn new() {}\n");
    let filtered = |paths: &[&str]| {
        filter_watcher_raw_paths_for_test(
            &WatcherFilterConfig::new(root.to_path_buf(), None),
            &matcher,
            paths.iter().map(|path| root.join(path)),
        )
        .changed
    };
    assert_eq!(
        filtered(&["src/lib.rs", "src/new.rs"]),
        BTreeSet::from([root.join("src/lib.rs")])
    );
    std::fs::remove_dir_all(root.join("src")).unwrap();
    assert_eq!(
        filtered(&["src", "src/lib.rs", "other"]),
        BTreeSet::from([
            root.join("src"),
            root.join("src/lib.rs"),
            root.join("other")
        ])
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
