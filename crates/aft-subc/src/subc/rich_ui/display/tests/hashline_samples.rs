use super::*;
use crate::protocol::{RawRequest, DEFAULT_SESSION_ID};

const PIN: &str = "tp2:edit:1b207fc7a048540b20fb1891e52cc9401ff322cb33d137783520ce3f70185b50:1";

fn request(command: &str, params: Value) -> RawRequest {
    RawRequest {
        id: command.into(),
        command: command.into(),
        lsp_hints: None,
        session_id: None,
        params,
    }
}

fn capture_patch(name: &str, patch: &str) -> (Value, Value) {
    let f = fixture_with_call("edit", name, Some(PIN.into()), json!({"patch":patch}));
    let root = f._dir.path().canonicalize().unwrap();
    let ctx = crate::subc::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(root.clone());
        config.storage_dir = Some(root.join("storage"));
    });
    assert!(ctx.hashline_bindings().register(
        &root,
        DEFAULT_SESSION_ID.into(),
        crate::hashline::integration::RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    ).effective);
    let mut patch = patch.to_owned();
    for (name, text) in [("before.txt", "old\n"), ("other.txt", "first\nsecond\n")] {
        let path = root.join(name);
        std::fs::write(&path, text).unwrap();
        let read = request("read", json!({"file":path,"_hashline_requested_path":name}));
        let response = crate::commands::read::handle_read(&read, &ctx);
        let tag = response.data["hashline_tag"].as_str().expect("tagged read");
        patch = patch.replace(&format!("#{name}]"), &format!("#{tag}]"));
    }
    let _active = enter(Some(&f.key));
    let response = crate::commands::hashline::handle_edit(&request("hashline_edit", json!({"patch":patch})), &ctx);
    assert!(response.success, "{}", response.data);
    handler_ready(Some(&f.key), &response);
    reply(&f.key, false, false, None);
    let mut record = Value::Null;
    let mut detail = Value::Null;
    for publication in publications() {
        match publication.kind {
            DisplayKind::Record => record = publication.body,
            DisplayKind::Detail => detail = publication.body,
            kind => panic!("unexpected publication {kind:?}"),
        }
    }
    (record, detail)
}

#[test]
fn hashline_display_reports_move_and_both_paths() {
    let (record, detail) = capture_patch("hashline-move", "[before.txt#before.txt]\nMV after.txt");
    assert_eq!(record["movedCount"], 1, "{record}");
    assert_eq!(record["fileCount"], 1);
    assert_eq!(record["path"], "after.txt");
    assert_eq!(record["addedLines"], 0);
    assert_eq!(record["removedLines"], 0);
    assert_eq!(detail["files"], json!([{"path":"after.txt","oldPath":"before.txt","change":"moved"}]));
}
