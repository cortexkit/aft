//! How often one file mutation makes the index store scan, and that a query
//! right after the mutation reads what it wrote. The contexts here have no file
//! watcher, so only the mutation itself can tell the index store.

use std::path::{Path, PathBuf};

use aft_engine::test_bridge::display_data::surfaces::{root_fixture_config, write};
use serde_json::{json, Value};

use crate::context::AppContext;
use crate::data_layer::checkout::source_work_for_test;
use crate::protocol::{RawRequest, Response};

struct Fixture {
    ctx: AppContext,
    root: PathBuf,
    _project: tempfile::TempDir,
    _storage: tempfile::TempDir,
}

fn fixture(files: &[(&str, &str)]) -> Fixture {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(project.path());
    for (path, text) in files {
        write(&root, path, text);
    }
    let config = root_fixture_config(&root, storage.path(), |config| {
        config.indexes.trigram = true;
        config.indexes.callgraph = false;
        config.indexes.semantic = false;
        config.format_on_edit = false;
    });
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    ctx.set_canonical_cache_root(root.clone());
    let data = ctx.data_checkout().unwrap();
    data.wait_for_memory_profile_idle_for_test();
    assert!(data.view().is_some(), "the text index was not published");
    assert!(!ctx.watcher_runtime_active());
    Fixture {
        ctx,
        root,
        _project: project,
        _storage: storage,
    }
}

impl Fixture {
    /// The scans `mutate` causes on this thread before it returns.
    fn scans(&self, mutate: impl FnOnce()) -> usize {
        let checkout = self.ctx.data_checkout().unwrap();
        let root = checkout.checkout().root();
        let before = source_work_for_test(root).scans;
        mutate();
        source_work_for_test(root).scans - before
    }

    fn call(
        &self,
        handler: impl FnOnce(&RawRequest, &AppContext) -> Response,
        command: &str,
        params: Value,
    ) -> Response {
        let request = RawRequest {
            id: command.into(),
            command: command.into(),
            params,
            session_id: None,
            lsp_hints: None,
        };
        let response = handler(&request, &self.ctx);
        assert!(response.success, "{command}: {response:?}");
        response
    }

    fn file(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    /// The project files the index store's current view holds with exactly the
    /// bytes now on disk.
    fn indexed(&self, path: &str) -> bool {
        let view = self.ctx.data_checkout().unwrap().view().unwrap();
        let record = view.current_state().get(path.as_bytes()).cloned();
        match std::fs::read(self.file(path)) {
            Ok(bytes) => record
                .is_some_and(|record| record.content == aft_store::ids::ContentKey::of(&bytes)),
            Err(_) => record.is_none(),
        }
    }

    fn grep(&self, pattern: &str) -> String {
        let response = self.call(
            crate::commands::grep::handle_grep,
            "grep",
            json!({"pattern": pattern}),
        );
        response.data.to_string()
    }
}

#[test]
fn a_patch_of_several_files_scans_once_and_the_next_query_reads_all_of_them() {
    let fixture = fixture(&[
        ("src/one.rs", "pub fn before_one() {}\n"),
        ("src/two.rs", "pub fn before_two() {}\n"),
        ("src/gone.rs", "pub fn before_gone() {}\n"),
    ]);
    let patch = "*** Begin Patch\n*** Update File: src/one.rs\n@@\n-pub fn before_one() {}\n+pub fn after_patch_one() {}\n*** Update File: src/two.rs\n@@\n-pub fn before_two() {}\n+pub fn after_patch_two() {}\n*** Add File: src/three.rs\n+pub fn after_patch_three() {}\n*** Delete File: src/gone.rs\n*** End Patch";
    let scans = fixture.scans(|| {
        fixture.call(
            crate::commands::apply_patch::handle_apply_patch,
            "apply_patch",
            json!({"patch_text": patch}),
        );
    });
    for path in ["src/one.rs", "src/two.rs", "src/three.rs", "src/gone.rs"] {
        assert!(fixture.indexed(path), "{path} is stale in the index");
    }
    let found = fixture.grep("after_patch_");
    for name in ["one", "two", "three"] {
        assert!(found.contains(&format!("after_patch_{name}")), "{found}");
    }
    assert!(!fixture.grep("before_").contains("before_gone"));
    assert_eq!(scans, 1);
}

#[test]
fn a_single_file_edit_scans_once_and_the_next_query_reads_it() {
    let fixture = fixture(&[("src/lib.rs", "pub fn version_0() {}\n")]);
    let file = fixture.file("src/lib.rs");
    let edits: [(&str, fn(&RawRequest, &AppContext) -> Response, Value); 4] = [
        (
            "write",
            crate::commands::write::handle_write,
            json!({"file": file, "content": "pub fn version_1() {}\n"}),
        ),
        (
            "edit_match",
            crate::commands::edit_match::handle_edit_match,
            json!({"file": file, "match": "version_1", "replacement": "version_2"}),
        ),
        (
            "batch",
            crate::commands::batch::handle_batch,
            json!({"file": file, "edits": [{"match": "version_2", "replacement": "version_3"}]}),
        ),
        (
            "edit_symbol",
            crate::commands::edit_symbol::handle_edit_symbol,
            json!({
                "file": file,
                "symbol": "version_3",
                "operation": "replace",
                "content": "pub fn version_4() {}",
            }),
        ),
    ];
    for (index, (command, handler, params)) in edits.into_iter().enumerate() {
        let scans = fixture.scans(|| {
            fixture.call(handler, command, params);
        });
        assert!(
            fixture.indexed("src/lib.rs"),
            "{command} left a stale index"
        );
        let name = format!("version_{}", index + 1);
        assert!(fixture.grep(&name).contains(&name), "{command}");
        assert_eq!(scans, 1, "{command}");
    }
}

#[test]
fn a_failed_patch_still_leaves_the_index_matching_the_disk() {
    let fixture = fixture(&[
        ("src/kept.ts", "const value = 1;\n"),
        ("src/broken.ts", "const value = 1;\n"),
    ]);
    // The second hunk breaks the syntax, so that file is written and then
    // restored, while the first file keeps its new text.
    let patch = "*** Begin Patch\n*** Update File: src/kept.ts\n@@\n-const value = 1;\n+const value = 2;\n*** Update File: src/broken.ts\n@@\n-const value = 1;\n+const value = {;\n*** End Patch";
    let scans = fixture.scans(|| {
        let response = fixture.call(
            crate::commands::apply_patch::handle_apply_patch,
            "apply_patch",
            json!({"patch_text": patch}),
        );
        assert_eq!(response.data["partial"], true, "{response:?}");
    });
    assert!(fixture.indexed("src/kept.ts"));
    assert!(fixture.indexed("src/broken.ts"));
    assert_eq!(scans, 1);
}

#[test]
fn a_mutation_of_several_folders_scans_once() {
    let fixture = fixture(&[
        ("a/one.rs", "pub fn one() {}\n"),
        ("b/two.rs", "pub fn two() {}\n"),
        ("three.rs", "pub fn three() {}\n"),
    ]);
    let targets = ["a", "b", "three.rs"].map(|path| fixture.file(path));
    let scans = fixture.scans(|| {
        let mutation = crate::runtime_drain::record_file_mutation(
            &fixture.ctx,
            targets.iter().map(|path| path.as_path()),
        );
        std::fs::write(fixture.file("a/new.rs"), "pub fn in_a() {}\n").unwrap();
        std::fs::remove_dir_all(fixture.file("b")).unwrap();
        std::fs::write(fixture.file("three.rs"), "pub fn changed() {}\n").unwrap();
        drop(mutation);
    });
    for path in ["a/one.rs", "a/new.rs", "b/two.rs", "three.rs"] {
        assert!(fixture.indexed(path), "{path} is stale in the index");
    }
    assert_eq!(scans, 1);
}

#[test]
fn finished_writes_are_indexed_while_the_command_still_waits() {
    let fixture = fixture(&[("src/lib.rs", "pub fn before() {}\n")]);
    let file = fixture.file("src/lib.rs");
    let scans = fixture.scans(|| {
        let mut mutation =
            crate::runtime_drain::record_leaf_file_mutation(&fixture.ctx, [Path::new(&file)]);
        std::fs::write(&file, "pub fn finished() {}\n").unwrap();
        mutation.writes_finished();
        assert!(fixture.indexed("src/lib.rs"));

        // A later write takes its own guard and is not lost.
        let later = crate::write_intent::record_paths([file.as_path()]);
        std::fs::write(&file, "pub fn later() {}\n").unwrap();
        drop(later);
        assert!(fixture.indexed("src/lib.rs"));
        drop(mutation);
    });
    assert_eq!(scans, 2, "one per report, and none when the guard drops");
}

/// A checker runs after the command reported its files, and can itself write
/// to one of them.
#[cfg(unix)]
#[test]
fn a_file_the_checker_rewrites_is_scanned_again_and_no_other_check_costs_a_scan() {
    use crate::sandbox_spawn::ToolLaunchPolicy;
    use aft_engine::test_bridge::bash_remote::ToolLaunchPolicyTestExt as _;

    let patch = "*** Begin Patch\n*** Update File: src/one.ts\n@@\n-export function stays() {}\n+export function patched() {}\n*** Update File: src/two.ts\n@@\n-export const two = 2;\n+export const two = 3;\n*** End Patch";
    let commands: [(&str, fn(&RawRequest, &AppContext) -> Response, Value); 2] = [
        (
            "apply_patch",
            crate::commands::apply_patch::handle_apply_patch,
            json!({"patch_text": patch, "validate": "full"}),
        ),
        (
            "move_symbol",
            crate::commands::move_symbol::handle_move_symbol,
            json!({
                "file": "src/one.ts",
                "symbol": "moves",
                "destination": "src/two.ts",
                "validate": "full",
            }),
        ),
    ];
    for (command, handler, params) in commands {
        for rewrites in [false, true] {
            let fixture = fixture(&[
                (
                    "src/one.ts",
                    "export function stays() {}\nexport function moves() {}\n",
                ),
                ("src/two.ts", "export const two = 2;\n"),
            ]);
            fixture.ctx.update_config(|config| {
                config.checker.insert("typescript".into(), "tsc".into());
            });
            let ran = fixture._storage.path().join("checker-ran");
            let mut script = format!("#!/bin/sh\nprintf ran > '{}'\n", ran.display());
            if rewrites {
                script.push_str(&format!(
                    "printf 'export const byChecker = 1;\\n' > '{}'\n",
                    fixture.file("src/two.ts").display()
                ));
            }
            let bin = fixture.file("node_modules/.bin");
            std::fs::create_dir_all(&bin).unwrap();
            crate::executable_cache::write_executable(&bin.join("tsc"), script.as_bytes()).unwrap();

            let scans = fixture.scans(|| {
                let policy = ToolLaunchPolicy::unconfined_for_test().shared();
                ToolLaunchPolicy::with_current(Some(policy), || {
                    fixture.call(handler, command, params.clone())
                });
            });
            assert!(ran.exists(), "{command}: the checker did not run");
            for path in ["src/one.ts", "src/two.ts"] {
                assert!(fixture.indexed(path), "{command}: {path} is stale");
            }
            assert_eq!(
                fixture.grep("byChecker").contains("byChecker = 1"),
                rewrites,
                "{command}"
            );
            assert_eq!(scans, 1 + usize::from(rewrites), "{command}");
        }
    }
}
