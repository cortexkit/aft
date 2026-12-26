//! Undo saves a file that changed outside AFT as a checkpoint. What that costs
//! a session that already has many of them, and what the reply says about it.

use super::handle_undo;
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const SESSION: &str = "undo-checkpoints";

struct Fixture {
    _dir: tempfile::TempDir,
    file: PathBuf,
    ctx: AppContext,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        {
            let mut backup = ctx.backup().lock();
            backup.set_storage_dir(root.join("backup"));
            backup.set_temp_path_policy_for_tests(false);
        }
        ctx.checkpoint().lock().set_storage_dir_for_harness(
            root.join("checkpoints"),
            crate::harness::Harness::Opencode,
        );
        let file = root.join("file.txt");
        std::fs::write(&file, "before").unwrap();
        Self {
            _dir: dir,
            file,
            ctx,
        }
    }

    /// AFT edits the file, an editor saves it, and the agent undoes AFT's edit.
    fn undo_after_an_outside_change(&self, per_file: bool) -> Response {
        std::fs::write(&self.file, "before").unwrap();
        let mut backup = self.ctx.backup().lock();
        backup
            .snapshot_with_op(SESSION, &self.file, "edit", Some("edit"))
            .unwrap()
            .unwrap();
        std::fs::write(&self.file, "edited by AFT").unwrap();
        backup.record_post_mutation_states();
        drop(backup);
        std::fs::write(&self.file, "saved by an editor").unwrap();
        let file: Option<&Path> = per_file.then_some(&self.file);
        let request: RawRequest = serde_json::from_value(json!({
            "id": "undo", "command": "undo", "session_id": SESSION, "file": file,
        }))
        .unwrap();
        let response = handle_undo(&request, &self.ctx);
        assert!(response.success, "{response:?}");
        assert_eq!(std::fs::read_to_string(&self.file).unwrap(), "before");
        response
    }

    fn checkpoints(&self) -> BTreeSet<String> {
        let checkpoints = self.ctx.checkpoint().lock().list(SESSION).unwrap();
        checkpoints.into_iter().map(|info| info.name).collect()
    }
}

#[test]
fn undo_keeps_every_named_checkpoint_and_names_the_one_that_went() {
    for per_file in [false, true] {
        let fixture = Fixture::new();
        let mine: BTreeSet<String> = (0..20).map(|index| format!("mine-{index:02}")).collect();
        for name in &mine {
            fixture
                .ctx
                .checkpoint()
                .lock()
                .create_for_files(SESSION, name, vec![fixture.file.clone()])
                .unwrap();
        }
        let mut saved = Vec::new();
        for _ in 0..20 {
            let response = fixture.undo_after_an_outside_change(per_file);
            assert!(response.data["evicted"].is_null(), "{response:?}");
            saved.push(response.data["external_change_checkpoint"].clone());
        }
        let response = fixture.undo_after_an_outside_change(per_file);
        assert_eq!(response.data["evicted"], json!([saved[0]]), "{response:?}");
        let left = fixture.checkpoints();
        assert!(left.is_superset(&mine), "{left:?}");
        assert_eq!(left.len(), 40);
    }
}
