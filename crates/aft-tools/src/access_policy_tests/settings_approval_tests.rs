//! File tools and the CortexKit settings folder, as a session with permission
//! cards sees it. A reply that asks for a permission is the card.

use super::request;
use crate::access_policy::{
    ask_route_guard, scope_guard, AccessGrant, AccessOperation, AskRoute, GrantKind,
    ACCESS_ASK_REQUIRED,
};
use crate::config::Config;
use crate::context::AppContext;
use crate::protocol::Response;
use aft_base::settings_approval::{FixedApproval, SettingsApproval, Tool, ToolCall};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct Fixture {
    ctx: AppContext,
    settings: PathBuf,
    base: PathBuf,
    _dir: tempfile::TempDir,
}

/// Says "on" this many times and "off" from then on.
struct OnFor(AtomicUsize);

impl SettingsApproval for OnFor {
    fn announced_on(&self) -> bool {
        true
    }

    fn holds_back(&self, _file: &str) -> bool {
        let left = self.0.load(Ordering::SeqCst);
        self.0.store(left.saturating_sub(1), Ordering::SeqCst);
        left > 0
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = crate::path_identity::canonicalize_normalized(dir.path());
        let root = base.join("project");
        let settings = base.join("config").join("cortexkit");
        for folder in [&root, &settings.join("nested")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                project_root: Some(root),
                storage_dir: Some(base.join("store")),
                ..Config::default()
            },
        );
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&base.join("grants.db")).unwrap(),
        )));
        Self {
            ctx,
            settings,
            base,
            _dir: dir,
        }
    }

    /// Run one tool call as the module does: a new scope for each call.
    fn call_with(
        &self,
        approval: Arc<dyn SettingsApproval>,
        once: Vec<AccessGrant>,
        command: &str,
        params: Value,
    ) -> Response {
        use crate::commands::{apply_patch, delete_file, edit_match, undo, write};
        let stamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": "settings-head", "kind": "head", "scope_epoch": 1,
            "owner_authorized": true
        }))
        .unwrap();
        let scope = crate::db::access_grants::ScopeKey::from_stamp(&stamp);
        crate::db::access_grants::register_scope(
            &self.ctx.db().unwrap().lock().unwrap(),
            &scope,
            None,
            &self.ctx.config(),
        )
        .unwrap();
        let _scope = scope_guard(Some(scope));
        let _route = ask_route_guard(Some(AskRoute::Consent { once, launch: None }));
        let tool = if command == "undo" {
            Tool::Undo
        } else {
            Tool::Write
        };
        // The module installs this for the writing tools only.
        let _settings = (command != "delete_file")
            .then(|| ToolCall::enter(approval, self.settings.clone(), tool));
        let request = request(command, params);
        let _steps = crate::run_tool_call::FinishUndoSteps(&self.ctx);
        match command {
            "write" => write::handle_write(&request, &self.ctx),
            "edit_match" => edit_match::handle_edit_match(&request, &self.ctx),
            "apply_patch" => apply_patch::handle_apply_patch(&request, &self.ctx),
            "undo" => undo::handle_undo(&request, &self.ctx),
            "delete_file" => delete_file::handle_delete_file(&request, &self.ctx),
            other => panic!("{other}"),
        }
    }

    fn call(&self, approval: &Arc<FixedApproval>, command: &str, params: Value) -> Response {
        self.call_with(approval.clone(), Vec::new(), command, params)
    }

    fn write(&self, approval: &Arc<FixedApproval>, path: &Path, text: &str) -> Response {
        self.call(approval, "write", json!({"file": path, "content": text}))
    }
}

fn assert_card(reply: &Response, path: &Path) {
    assert!(!reply.success, "{:?}", reply.data);
    assert_eq!(reply.data["code"], ACCESS_ASK_REQUIRED, "{:?}", reply.data);
    assert_eq!(reply.data["ask"]["path"], json!(path));
    assert_eq!(reply.data["ask"]["mode"], "write");
}

fn assert_done(reply: &Response) {
    assert!(reply.success, "{:?}", reply.data);
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn settings_file_needs_no_card_while_settings_approval_is_on() {
    let f = Fixture::new();
    let on = FixedApproval::new(true, true);
    let file = f.settings.join("sample.jsonc");

    assert_done(&f.write(&on, &file, "{\n  // Mine.\n  \"a\": 1\n}\n"));
    assert_done(&f.call(
        &on,
        "edit_match",
        json!({"file": file, "match": "\"a\": 1", "replacement": "\"a\": 2"}),
    ));
    assert_eq!(read(&file), "{\n  // Mine.\n  \"a\": 2\n}\n");
    let patch = format!(
        "*** Begin Patch\n*** Update File: {0}/sample.jsonc\n@@\n-  \"a\": 2\n+  \"a\": 3\n*** Add File: {0}/new.jsonc\n+{{}}\n*** End Patch",
        f.settings.display()
    );
    assert_done(&f.call(&on, "apply_patch", json!({"patch_text": patch})));
    assert_eq!(read(&file), "{\n  // Mine.\n  \"a\": 3\n}\n");
    assert_eq!(read(&f.settings.join("new.jsonc")), "{}\n");
    assert_done(&f.call(
        &on,
        "edit_match",
        json!({"op": "append", "file": f.settings.join("new.jsonc"), "appendContent": "// End.\n"}),
    ));
    assert_eq!(read(&f.settings.join("new.jsonc")), "{}\n// End.\n");
}

#[test]
fn settings_file_needs_the_card_unless_the_service_says_that_approval_is_on() {
    let f = Fixture::new();
    let file = f.settings.join("sample.jsonc");
    std::fs::write(&file, "{}\n").unwrap();
    // Off, a service that doesn't answer or doesn't know the question, and an
    // answer without the announcement.
    for (announced, answer) in [(false, false), (true, false), (false, true)] {
        let approval = FixedApproval::new(announced, answer);
        assert_card(&f.write(&approval, &file, "{\"a\": 1}\n"), &file);
        assert_eq!(read(&file), "{}\n");
    }
    // The person's card still opens the file, whatever the service says.
    let grant = AccessGrant {
        path: file.clone(),
        kind: GrantKind::File,
        operation: AccessOperation::Write,
    };
    assert_done(&f.call_with(
        FixedApproval::new(false, false),
        vec![grant],
        "write",
        json!({"file": file, "content": "{\"a\": 1}\n"}),
    ));
    assert_eq!(read(&file), "{\"a\": 1}\n");
}

#[test]
fn settings_approval_switched_off_between_two_writes_brings_the_card_back() {
    let f = Fixture::new();
    let approval = FixedApproval::new(true, true);
    let file = f.settings.join("sample.jsonc");
    assert_done(&f.write(&approval, &file, "{\"a\": 1}\n"));
    // The answer changes before the announcement arrives.
    approval.answer.store(false, Ordering::SeqCst);
    assert_card(&f.write(&approval, &file, "{\"a\": 2}\n"), &file);
    assert_card(&f.call(&approval, "undo", json!({"file": file})), &file);
    assert_eq!(read(&file), "{\"a\": 1}\n");
}

#[test]
fn settings_approval_switched_off_during_a_write_leaves_the_file_unchanged() {
    let f = Fixture::new();
    let file = f.settings.join("sample.jsonc");
    std::fs::write(&file, "{\"a\": 1}\n").unwrap();
    let new = f.settings.join("new.jsonc");
    for (command, params) in [
        ("write", json!({"file": file, "content": "{\"a\": 2}\n"})),
        (
            "edit_match",
            json!({"file": file, "match": "1", "replacement": "2"}),
        ),
        (
            "edit_match",
            json!({"op": "append", "file": file, "appendContent": "// more\n"}),
        ),
        ("write", json!({"file": new, "content": "{}\n"})),
        (
            "edit_match",
            json!({"op": "append", "file": new, "appendContent": "{}\n"}),
        ),
    ] {
        // One "on" admits the call. The answer right before the write is "off".
        let once = Arc::new(OnFor(AtomicUsize::new(1)));
        let reply = f.call_with(once, Vec::new(), command, params.clone());
        assert!(!reply.success, "{params}: {:?}", reply.data);
        assert!(
            reply.data["message"]
                .as_str()
                .unwrap()
                .contains("needs outside-access permission"),
            "{:?}",
            reply.data
        );
        assert_eq!(read(&file), "{\"a\": 1}\n", "{params}");
        assert!(!new.exists(), "{params}");
        let names = std::fs::read_dir(&f.settings).unwrap().count();
        assert_eq!(names, 2, "{params}: no temporary file stays");
    }
}

#[test]
fn settings_files_that_nobody_holds_back_keep_the_card_while_approval_is_on() {
    let f = Fixture::new();
    let on = FixedApproval::holding(&["sample.jsonc", "aft.jsonc"]);
    assert_done(&f.write(&on, &f.settings.join("sample.jsonc"), "{}\n"));
    // The settings of a plugin that is no module, and AFT's own.
    for name in ["other.jsonc", "aft.jsonc"] {
        let file = f.settings.join(name);
        assert_card(&f.write(&on, &file, "{}\n"), &file);
        assert!(!file.exists(), "{name}");
    }
}

#[test]
fn settings_module_files_keep_the_same_permission_as_plugin_settings() {
    let f = Fixture::new();
    let on = FixedApproval::new(true, true);
    for name in [
        "aft.jsonc",
        "aft.module.jsonc",
        "magic-context.module.jsonc",
    ] {
        let file = f.settings.join(name);
        assert_card(&f.write(&on, &file, "{}\n"), &file);
        assert!(!file.exists(), "{name}");
        let patch = format!(
            "*** Begin Patch\n*** Add File: {}\n+{{}}\n*** End Patch",
            file.display()
        );
        assert_card(
            &f.call(&on, "apply_patch", json!({"patch_text": patch})),
            &file,
        );
        assert!(!file.exists(), "{name}");

        std::fs::write(&file, "{}\n").unwrap();
        assert_card(
            &f.call(
                &on,
                "edit_match",
                json!({"file": file, "match": "{}", "replacement": "{ }"}),
            ),
            &file,
        );
        assert_card(&f.call(&on, "delete_file", json!({"file": file})), &file);
        let moved = file.with_extension("moved.jsonc");
        let patch = format!("*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-{{}}\n+{{ }}\n*** End Patch", file.display(), moved.display());
        assert_card(
            &f.call(&on, "apply_patch", json!({"patch_text": patch})),
            &file,
        );
        assert!(!moved.exists());
        assert_eq!(read(&file), "{}\n");
    }
}

#[test]
fn other_places_and_names_keep_the_card_while_settings_approval_is_on() {
    let f = Fixture::new();
    let on = FixedApproval::new(true, true);
    let elsewhere = f.base.join("elsewhere.jsonc");
    std::fs::write(&elsewhere, "{}\n").unwrap();
    let shared = f.settings.join("shared.jsonc");
    std::fs::hard_link(&elsewhere, &shared).unwrap();
    for path in [
        f.settings.join("notes.json"),
        f.settings.join("sample.jsonc.txt"),
        f.settings.join("nested").join("sample.jsonc"),
        shared,
        elsewhere.clone(),
    ] {
        assert_card(&f.write(&on, &path, "changed\n"), &path);
    }
    #[cfg(unix)]
    {
        let link = f.settings.join("link.jsonc");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        // The card names the file that the link leads to.
        assert_card(&f.write(&on, &link, "changed\n"), &elsewhere);
    }
    assert_eq!(read(&elsewhere), "{}\n");
}

#[test]
fn deleting_or_moving_a_settings_file_keeps_the_card_while_approval_is_on() {
    let f = Fixture::new();
    let on = FixedApproval::new(true, true);
    let file = f.settings.join("sample.jsonc");
    std::fs::write(&file, "{}\n").unwrap();
    assert_card(&f.call(&on, "delete_file", json!({"file": file})), &file);
    let name = file.display();
    for patch in [
        format!("*** Begin Patch\n*** Delete File: {name}\n*** End Patch"),
        format!(
            "*** Begin Patch\n*** Update File: {name}\n*** Move to: {}/other.jsonc\n@@\n-{{}}\n+{{ }}\n*** End Patch",
            f.settings.display()
        ),
    ] {
        assert_card(
            &f.call(&on, "apply_patch", json!({"patch_text": patch})),
            &file,
        );
    }
    assert_eq!(read(&file), "{}\n");
}

#[test]
fn undo_of_a_settings_edit_needs_no_card_while_settings_approval_is_on() {
    let f = Fixture::new();
    let on = FixedApproval::new(true, true);
    let file = f.settings.join("sample.jsonc");
    assert_done(&f.write(&on, &file, "{\"a\": 1}\n"));
    assert_done(&f.write(&on, &file, "{\"a\": 2}\n"));
    assert_done(&f.call(&on, "undo", json!({"file": file})));
    assert_eq!(read(&file), "{\"a\": 1}\n");

    // Without a file name, undo takes back the last operation: the creation.
    // It asks the service again before it changes anything.
    let once = Arc::new(OnFor(AtomicUsize::new(1)));
    let reply = f.call_with(once, Vec::new(), "undo", json!({}));
    assert!(!reply.success, "{:?}", reply.data);
    assert_eq!(read(&file), "{\"a\": 1}\n");
    assert_done(&f.call(&on, "undo", json!({})));
    assert!(!file.exists());
}
