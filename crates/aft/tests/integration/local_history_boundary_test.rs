use std::fs;
use std::path::{Path, PathBuf};

use aft::backup::boundary::{with_history_admission, with_history_boundary_write_failure_for_test};
use aft::commands::{restore_checkpoint, undo, write};
use aft::config::Config;
use aft::config_live::replace_daemon_history;
use aft::config_resolve::ConfigTier;
use aft::context::AppContext;
use aft::harness::Harness;
use aft::protocol::{RawRequest, Response};
use aft::subc_config::{ApprovedUser, UserViewProvenance};
use serde_json::{json, Value};

const RECORD: &str = "history-boundary.json";

struct Fixture {
    _root: tempfile::TempDir,
    project: PathBuf,
    storage: PathBuf,
    user: ApprovedUser,
}

impl Fixture {
    fn new() -> Self {
        let parent = crate::test_helpers::manifest_dir().join("../../target/local-history-tests");
        fs::create_dir_all(&parent).unwrap();
        let root = tempfile::tempdir_in(parent).unwrap();
        let path = root.path().canonicalize().unwrap();
        let project = path.join("project");
        let storage = path.join("store");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&storage).unwrap();
        fs::write(project.join("file.txt"), "original\n").unwrap();
        Self {
            _root: root,
            project,
            storage,
            user: ApprovedUser::new(tier(true)),
        }
    }

    fn open(&self) -> AppContext {
        let ctx = AppContext::new(
            Box::new(aft::parser::TreeSitterProvider::new()),
            Config {
                project_root: Some(self.project.clone()),
                storage_dir: Some(self.storage.clone()),
                harness: Some(Harness::Opencode),
                ..Config::default()
            },
        );
        assert_eq!(ctx.storage_dir(), self.storage);
        ctx.backup().lock().set_storage_dir(self.storage.clone());
        ctx
    }

    fn change(&self, ctx: &AppContext, enabled: bool) -> std::io::Result<()> {
        replace_daemon_history(
            ctx,
            &self.user,
            tier(enabled),
            UserViewProvenance::VERIFIED,
            false,
        )
    }

    fn read(&self) -> String {
        fs::read_to_string(self.project.join("file.txt")).unwrap()
    }
}

fn tier(enabled: bool) -> ConfigTier {
    ConfigTier {
        tier: "user".into(),
        source: "synthetic approved settings".into(),
        doc: json!({"backup":{"enabled":enabled}}).to_string(),
    }
}

fn call(
    ctx: &AppContext,
    command: &str,
    params: Value,
    handler: fn(&RawRequest, &AppContext) -> Response,
) -> Response {
    let request = RawRequest {
        id: command.into(),
        command: command.into(),
        params,
        lsp_hints: None,
        session_id: Some("failed-boundary-write".into()),
    };
    with_history_admission(ctx.admit_local_history(Some(&Harness::Opencode)), || {
        let _finish = aft::run_tool_call::FinishUndoSteps(ctx);
        handler(&request, ctx)
    })
}

fn edit(ctx: &AppContext, content: &str, enabled: bool) {
    let result = call(
        ctx,
        "write",
        json!({"file":"file.txt", "content": content}),
        write::handle_write,
    );
    assert!(result.success, "{result:?}");
    if enabled {
        assert!(result.data["backup_id"].is_string(), "{result:?}");
    } else {
        assert_eq!(
            result.data["backup_skipped_reason"], "disabled",
            "{result:?}"
        );
    }
}

fn undo_file(ctx: &AppContext) -> Response {
    call(ctx, "undo", json!({"file":"file.txt"}), undo::handle_undo)
}

fn assert_refusal(response: Response, code: &str) {
    assert!(!response.success, "{response:?}");
    assert_eq!(response.data["code"], code, "{response:?}");
}

fn assert_write_error(result: std::io::Result<()>) {
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("injected local history boundary write failure"));
}

fn saved_record(storage: &Path) -> Vec<u8> {
    fs::read(storage.join(RECORD)).unwrap()
}

#[test]
fn failed_off_write_fences_earlier_steps_after_enable_in_the_same_process() {
    let _storage = crate::test_helpers::without_storage_override();
    let f = Fixture::new();
    let ctx = f.open();
    f.change(&ctx, true).unwrap();
    edit(&ctx, "recorded\n", true);

    assert_write_error(with_history_boundary_write_failure_for_test(|| {
        f.change(&ctx, false)
    }));
    assert!(!f.storage.join(RECORD).exists());
    assert_refusal(undo_file(&ctx), "backups_disabled");
    edit(&ctx, "not recorded\n", false);

    f.change(&ctx, true).unwrap();
    assert_refusal(undo_file(&ctx), "no_undo_history");
    assert_eq!(f.read(), "not recorded\n");
    edit(&ctx, "fresh edit\n", true);
    let result = undo_file(&ctx);
    assert!(result.success, "{result:?}");
    assert_eq!(f.read(), "not recorded\n");
    assert_refusal(undo_file(&ctx), "no_undo_history");
}

#[test]
fn failed_on_write_preserves_the_committed_off_boundary() {
    let _storage = crate::test_helpers::without_storage_override();
    let f = Fixture::new();
    let ctx = f.open();
    f.change(&ctx, true).unwrap();
    edit(&ctx, "recorded\n", true);
    f.change(&ctx, false).unwrap();
    let off_record = saved_record(&f.storage);

    assert_write_error(with_history_boundary_write_failure_for_test(|| {
        f.change(&ctx, true)
    }));
    assert_eq!(saved_record(&f.storage), off_record);
    assert_refusal(undo_file(&ctx), "backups_disabled");
    edit(&ctx, "while enable failed\n", false);
    assert_eq!(saved_record(&f.storage), off_record);

    f.change(&ctx, true).unwrap();
    assert_ne!(saved_record(&f.storage), off_record);
    assert_refusal(undo_file(&ctx), "no_undo_history");
    assert_eq!(f.read(), "while enable failed\n");
}

#[test]
fn undo_after_reopening_failed_off_write_saves_unrecorded_content_as_a_checkpoint() {
    let _storage = crate::test_helpers::without_storage_override();
    let f = Fixture::new();
    {
        let ctx = f.open();
        f.change(&ctx, true).unwrap();
        edit(&ctx, "recorded\n", true);
        assert_write_error(with_history_boundary_write_failure_for_test(|| {
            f.change(&ctx, false)
        }));
        edit(&ctx, "not recorded\n", false);
        assert!(!f.storage.join(RECORD).exists());
    }
    let reopened = f.open();
    f.change(&reopened, true).unwrap();
    let result = undo_file(&reopened);
    assert!(result.success, "{result:?}");
    assert_eq!(f.read(), "original\n");
    let name = result.data["external_change_checkpoint"]
        .as_str()
        .expect("undo saved the newer content before overwriting it");
    let restored = call(
        &reopened,
        "restore_checkpoint",
        json!({"name": name}),
        restore_checkpoint::handle_restore_checkpoint,
    );
    assert!(restored.success, "{restored:?}");
    assert_eq!(f.read(), "not recorded\n");
}
