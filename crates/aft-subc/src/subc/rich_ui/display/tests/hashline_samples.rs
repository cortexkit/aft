use super::*;
use crate::protocol::{RawRequest, DEFAULT_SESSION_ID};
use crate::subc::tool_views::{checker, legacy_pins, view};
use occipital_lang::{Profile, Tree, TreeNode, TreeValue};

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

fn register_context(root: &Path) -> Arc<crate::context::AppContext> {
    let ctx = crate::subc::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(root.into());
        config.storage_dir = Some(root.join("storage"));
    });
    assert!(
        ctx.hashline_bindings()
            .register(
                root,
                DEFAULT_SESSION_ID,
                crate::hashline::integration::RegistrationRequest {
                    configured_enabled: true,
                    edit_slot_survives: true,
                    read_slot_survives: true,
                },
            )
            .effective
    );
    ctx
}

fn capture_patch(name: &str, patch: &str, held_for_consent: bool) -> Value {
    let f = fixture_with_call("edit", name, Some(PIN.into()), json!({"patch":patch}));
    let root = f._dir.path().canonicalize().unwrap();
    let ctx = register_context(&root);
    let mut patch = patch.to_owned();
    for (name, text) in [("before.txt", "old\n"), ("other.txt", "first\nsecond\n")] {
        let path = root.join(name);
        std::fs::write(&path, text).unwrap();
        let read = request("read", json!({"file":path,"_hashline_requested_path":name}));
        let response = crate::commands::read::handle_read(&read, &ctx);
        let tag = response.data["hashline_tag"].as_str().expect("tagged read");
        patch = patch.replace(&format!("#{name}]"), &format!("#{tag}]"));
    }
    capture_response(&f, &ctx, patch, held_for_consent)
}

fn capture_response(
    f: &Fixture,
    ctx: &crate::context::AppContext,
    patch: String,
    held_for_consent: bool,
) -> Value {
    if held_for_consent {
        reply(&f.key, true, false, Some("consent"));
        person_answered(&f.key);
    }
    let _active = enter(Some(&f.key));
    let input = json!({"patch":patch});
    let response =
        crate::commands::hashline::handle_edit(&request("hashline_edit", input.clone()), ctx);
    assert!(response.success, "{}", response.data);
    handler_ready(Some(&f.key), &response);
    reply(&f.key, false, false, None);
    let mut sample = json!({"input":input,"isError":false});
    for publication in publications() {
        let field = match publication.kind {
            DisplayKind::Record => "record",
            DisplayKind::Completion => "completion",
            DisplayKind::Detail => "detail",
            kind => panic!("unexpected publication {kind:?}"),
        };
        assert!(sample.get(field).is_none(), "duplicate {field}");
        sample[field] = publication.body;
    }
    sample
}

#[test]
fn hashline_display_reports_move_and_both_paths() {
    let sample = capture_patch(
        "hashline-move",
        "[before.txt#before.txt]\nMV after.txt",
        false,
    );
    let record = &sample["record"];
    assert_eq!(record["movedCount"], 1, "{record}");
    assert_eq!(record["fileCount"], 1);
    assert_eq!(record["path"], "after.txt");
    assert_eq!(record["addedLines"], 0);
    assert_eq!(record["removedLines"], 0);
    assert_eq!(
        sample["detail"]["files"],
        json!([{"path":"after.txt","oldPath":"before.txt","change":"moved"}])
    );
}

#[test]
fn hashline_display_reports_a_plain_edit_and_a_move_after_edits() {
    for (operation, path, modified, moved) in [
        ("", "before.txt", 1, 0),
        ("\nMV after.txt", "after.txt", 0, 1),
    ] {
        let sample = capture_patch(
            "hashline-replace",
            &format!("[before.txt#before.txt]\nPUT 1:\n+new{operation}"),
            false,
        );
        let record = &sample["record"];
        assert_eq!(record["fileCount"], 1);
        assert_eq!(record["modifiedCount"], modified);
        assert_eq!(record["movedCount"], moved);
        assert_eq!(record["path"], path);
        assert_eq!(record["addedLines"], 1);
        assert_eq!(record["removedLines"], 1);
        assert_eq!(sample["detail"]["files"][0]["path"], path);
        assert_eq!(
            sample["detail"]["hunks"][0]["lines"],
            json!([
                {"kind":"delete","text":"old"}, {"kind":"add","text":"new"}
            ])
        );
    }
}

#[test]
fn hashline_display_reports_cut_and_remove_across_files_in_the_completion() {
    let sample = capture_patch(
        "hashline-multi",
        "[before.txt#before.txt]\nREM\n[other.txt#other.txt]\nCUT 1",
        true,
    );
    assert_eq!(sample["record"]["outcome"], "held");
    let completion = &sample["completion"];
    assert_eq!(completion["outcome"], "success");
    assert_eq!(completion["fileCount"], 2);
    assert_eq!(completion["modifiedCount"], 1);
    assert_eq!(completion["deletedCount"], 1);
    assert_eq!(completion["createdCount"], 0);
    assert_eq!(completion["movedCount"], 0);
    assert_eq!(completion["addedLines"], 0);
    assert_eq!(completion["removedLines"], 2);
    assert!(completion.get("path").is_none());
    // Each file also names its run of the shared hunks, so the page can draw
    // them under that file's name.
    assert_eq!(
        sample["detail"]["files"],
        json!([
            {"change":"deleted","path":"before.txt","firstHunk":0,"hunkCount":1},
            {"change":"modified","path":"other.txt","firstHunk":1,"hunkCount":1}
        ])
    );
}

#[test]
fn hashline_display_does_not_merge_a_deleted_file_with_a_move_to_its_path() {
    let sample = capture_patch(
        "hashline-replace-by-move",
        "[other.txt#other.txt]\nREM\n[before.txt#before.txt]\nMV other.txt",
        false,
    );
    assert_eq!(sample["record"]["fileCount"], 2);
    assert_eq!(sample["record"]["deletedCount"], 1);
    assert_eq!(sample["record"]["movedCount"], 1);
    assert_eq!(sample["record"]["removedLines"], 2);
    // Both entries share a path, so each names its hunks by position: the
    // move changed no lines and owns none.
    assert_eq!(
        sample["detail"]["files"],
        json!([
            {"change":"deleted","path":"other.txt","firstHunk":0,"hunkCount":1},
            {"change":"moved","path":"other.txt","oldPath":"before.txt","firstHunk":1,"hunkCount":0}
        ])
    );
}

#[cfg(unix)]
#[test]
fn hashline_display_reports_comment_edits_without_a_project_path() {
    const CHILD: &str = "AFT_TEST_HASHLINE_DISPLAY_COMMENT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // The native GitHub reader launches `gh` by name. Give only this test
        // process the fake executable so no network or other test uses it.
        let bin = tempfile::tempdir().unwrap();
        crate::executable_cache::write_executable(
            &bin.path().join("gh"),
            br##"#!/bin/sh
case "$1 $2" in
  "issue view") printf '%s\n' '{"number":7,"title":"Fixture","state":"OPEN","body":"issue","url":"https://github.com/owner/repo/issues/7","comments":[{"author":{"login":"aft-bot"},"body":"old","url":"https://github.com/owner/repo/issues/7#issuecomment-901","createdAt":"2026-09-10T12:00:00Z"}]}' ;;
  "api --method") cat >/dev/null; printf '%s\n' '{}' ;;
  "api "*) printf '%s\n' '[]' ;;
  *) exit 1 ;;
esac
"##,
        )
        .unwrap();
        let path = std::env::join_paths(std::iter::once(bin.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    module_path!(),
                    "::hashline_display_reports_comment_edits_without_a_project_path"
                )
                .split_once("::")
                .unwrap()
                .1,
            ])
            .env(CHILD, "1")
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return;
    }

    let f = fixture_with_pin("edit", "hashline-comment", Some(PIN.into()));
    let ctx = register_context(&f._dir.path().canonicalize().unwrap());
    ctx.update_config(|config| {
        config.github.read = true;
        config.github.write = true;
        config.github.shim = false;
    });
    let address = "issue://owner/repo/7/comments/1";
    let read = request("read", json!({"file":address}));
    let response = crate::commands::read::handle_read(&read, &ctx);
    let tag = response.data["hashline_tag"]
        .as_str()
        .unwrap_or_else(|| panic!("{response:?}"));
    let sample = capture_response(&f, &ctx, format!("[{address}#{tag}]\nPUT 1:\n+new"), false);
    let record = &sample["record"];
    assert_eq!(record["fileCount"], 1);
    assert_eq!(record["modifiedCount"], 1);
    assert_eq!(record["location"], "outside_project");
    assert!(record.get("path").is_none());
    assert_eq!(record["addedLines"], 1);
    assert_eq!(record["removedLines"], 1);
    assert_eq!(
        sample["detail"]["files"],
        json!([{"change":"modified","location":"outside_project"}])
    );
    assert_eq!(
        sample["detail"]["hunks"][0]["lines"],
        json!([
            {"kind":"delete","text":"old"}, {"kind":"add","text":"new"}
        ])
    );
}

fn render(pin: &str, slot: &str, profile: Profile, sample: &Value) -> Tree {
    let manifest = view(pin).unwrap();
    checker::evaluate(
        pin,
        &manifest.template[slot],
        &manifest.record_schema,
        &manifest.tool.as_ref().unwrap().input_schema,
        sample,
        profile,
    )
}

fn has_component(nodes: &[TreeNode], component: &str, property: &str, value: &str) -> bool {
    nodes.iter().any(|node| match node {
        TreeNode::Component {
            name,
            props,
            children,
            ..
        } => {
            (name.as_str() == component
                && props.iter().any(|(key, item)| {
                    key.as_str() == property
                        && matches!(item, TreeValue::String(text) if text.as_str() == value)
                }))
                || has_component(children, component, property, value)
        }
        TreeNode::Markdown { children, .. } => has_component(children, component, property, value),
        _ => false,
    })
}

#[test]
fn hashline_display_templates_render_moves_from_records_and_completions() {
    for held in [false, true] {
        let sample = capture_patch(
            "hashline-view-move",
            "[before.txt#before.txt]\nMV after.txt",
            held,
        );
        let row = render(PIN, "row", Profile::ToolRow, &sample);
        assert!(
            has_component(&row.blocks, "ToolHeader", "title", "after.txt"),
            "{row:?}"
        );
        assert!(
            has_component(&row.blocks, "ToolText", "text", "rename"),
            "{row:?}"
        );
        let page = render(PIN, "page", Profile::ToolPage, &sample);
        assert!(
            has_component(&page.blocks, "CardHeader", "title", "after.txt"),
            "{page:?}"
        );
        assert!(
            has_component(&page.blocks, "ToolText", "text", "rename from before.txt"),
            "{page:?}"
        );
        assert!(
            has_component(&page.blocks, "ToolText", "text", "rename to after.txt"),
            "{page:?}"
        );
    }
}

#[test]
fn hashline_display_keeps_the_normal_edit_pin_rendering_its_real_record() {
    let sample = super::file_page_samples::capture_with_setup(
        "edit",
        "normal-edit-view",
        json!({"path":"src/sample.txt","edits":[{"oldString":"an old example","newString":"a new example"}]}),
        |_, _| {},
    );
    let pin = legacy_pins()
        .find(|pin| pin.starts_with("tp1:edit:"))
        .unwrap();
    assert_eq!(sample["record"]["modifiedCount"], 1);
    let row = render(pin, "row", Profile::ToolRow, &sample);
    assert!(
        has_component(&row.blocks, "ToolHeader", "title", "sample.txt"),
        "{row:?}"
    );
    let page = render(pin, "page", Profile::ToolPage, &sample);
    assert!(
        has_component(
            &page.blocks,
            "CardHeader",
            "subtitle",
            "Applied · 1 change · +1 −1"
        ),
        "{page:?}"
    );
}
