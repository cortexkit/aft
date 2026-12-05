use super::*;
use crate::protocol::RawRequest;
use crate::subc::tool_views::{checker, view, SHIPPED};
use occipital_lang::{Profile, TreeNode, TreeValue};

const FIXTURE: &str = "../aft/tests/fixtures/tool_views/file-page-samples.json";

fn capture(tool: &str, name: &str, input: Value) -> Value {
    let mut sample = capture_with_setup(tool, name, input, |_, _| {});
    render_page(&mut sample);
    sample
}

fn capture_with_setup(
    tool: &str,
    name: &str,
    input: Value,
    setup: impl FnOnce(&std::path::Path, &crate::context::AppContext),
) -> Value {
    let pin = SHIPPED
        .keys()
        .find(|pin| pin.starts_with(&format!("tp1:{tool}:")))
        .unwrap();
    let f = fixture_with_call(tool, name, Some(pin.clone()), input.clone());
    let root = f._dir.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/sample.txt"), "an old example\n").unwrap();
    std::fs::write(root.join("src/second.txt"), "an old example\n").unwrap();
    std::fs::write(
        root.join("src/long.txt"),
        format!(
            "an old example\n{}a final example\n",
            "context\n".repeat(10)
        ),
    )
    .unwrap();
    let ctx = crate::subc::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(root.into());
        config.storage_dir = Some(root.join("storage"));
        config.format_on_edit = false;
    });
    setup(root, &ctx);
    let mut params = match tool {
        "edit" => json!({"file":root.join(input["path"].as_str().unwrap()),"edits":input["edits"]}),
        "write" => {
            json!({"file":root.join(input["path"].as_str().unwrap()),"content":input["content"]})
        }
        "patch" => json!({"patch_text":input["patchText"]}),
        _ => unreachable!(),
    };
    params["id"] = json!(name);
    params["command"] = json!(match tool {
        "edit" => "batch",
        "patch" => "apply_patch",
        other => other,
    });
    let request: RawRequest = serde_json::from_value(params).unwrap();
    let active = enter(Some(&f.key));
    let dispatch = || match tool {
        "edit" => crate::commands::batch::handle_batch(&request, &ctx),
        "write" => crate::commands::write::handle_write(&request, &ctx),
        "patch" => crate::commands::apply_patch::handle_apply_patch(&request, &ctx),
        _ => unreachable!(),
    };
    let response = dispatch();
    handler_ready(Some(&f.key), &response);
    reply(
        &f.key,
        false,
        !response.success,
        response.data["code"].as_str(),
    );
    drop(active);
    if !response.success {
        assert_eq!(
            serde_json::to_vec(&response).unwrap(),
            serde_json::to_vec(&dispatch()).unwrap()
        );
    }

    let mut sample = json!({"name":name,"tool":tool,"input":input,"isError":!response.success});
    for mut publication in publications() {
        let field = match publication.kind {
            DisplayKind::Record => {
                publication.body["durationMs"] = json!(0);
                "record"
            }
            DisplayKind::Detail => "detail",
            kind => panic!("{name}: unexpected publication kind {kind:?}"),
        };
        assert!(sample.get(field).is_none(), "{name}: duplicate {field}");
        sample[field] = publication.body;
    }
    assert!(sample["record"].is_object(), "{name}: {response:?}");
    sample
}

fn render_page(sample: &mut Value) {
    let tool = sample["tool"].as_str().unwrap();
    let name = sample["name"].as_str().unwrap();
    let pin = SHIPPED
        .keys()
        .find(|pin| pin.starts_with(&format!("tp1:{tool}:")))
        .unwrap();
    let manifest = view(pin).unwrap();
    let tree = checker::evaluate(
        name,
        &manifest.template["page"],
        &manifest.record_schema,
        &manifest.tool.as_ref().unwrap().input_schema,
        sample,
        Profile::ToolPage,
    );
    sample["page"] = json!(tree.blocks.iter().map(component).collect::<Vec<_>>());
}

fn component(node: &TreeNode) -> Value {
    match node {
        TreeNode::Component {
            name,
            props,
            children,
        } => {
            assert!(
                children.is_empty(),
                "unexpected page component children: {node:?}"
            );
            json!({"component":name.as_str(),"props":props.iter().map(|(key, value)| {
                (key.as_str().to_owned(), prop_value(value))
            }).collect::<serde_json::Map<_, _>>()})
        }
        TreeNode::Markdown { children, .. } if children.len() == 1 => component(&children[0]),
        _ => panic!("unexpected page node: {node:?}"),
    }
}

fn prop_value(value: &TreeValue) -> Value {
    match value {
        TreeValue::Null => Value::Null,
        TreeValue::String(value) => json!(value.as_str()),
        TreeValue::Number(value) => serde_json::from_str(&value.to_string()).unwrap(),
        TreeValue::Boolean(value) => json!(value),
        TreeValue::List(items) => Value::Array(items.iter().map(prop_value).collect()),
        TreeValue::Record(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.as_str().to_owned(), prop_value(value)))
                .collect(),
        ),
        _ => panic!("unexpected page property: {value:?}"),
    }
}

fn patch_failure_sample(name: &str, changes: &str) -> Value {
    capture(
        "patch",
        name,
        json!({"patchText":format!("*** Begin Patch\n{changes}*** End Patch")}),
    )
}

#[cfg(unix)]
#[test]
fn write_page_shows_the_formatter_output_instead_of_the_requested_text() {
    use crate::sandbox_spawn::ToolLaunchPolicy;
    use aft_engine::test_bridge::bash_remote::ToolLaunchPolicyTestExt as _;

    let input = json!({"path":"src/new.ts","content":"const answer=42\n"});
    let mut sample = ToolLaunchPolicy::with_current(
        Some(ToolLaunchPolicy::unconfined_for_test().shared()),
        || {
            capture_with_setup("write", "write-formatted", input, |root, ctx| {
                let bin = root.join("node_modules/.bin");
                std::fs::create_dir_all(&bin).unwrap();
                crate::executable_cache::write_executable(
                    &bin.join("prettier"),
                    b"#!/bin/sh\nprintf 'const answer = 42;\nconst extra = 1;\n' > \"$2\"\n",
                )
                .unwrap();
                ctx.update_config(|config| {
                    config.format_on_edit = true;
                    config
                        .formatter
                        .insert("typescript".into(), "prettier".into());
                });
            })
        },
    );
    render_page(&mut sample);
    assert_eq!(sample["record"]["addedLines"], 2, "{sample}");
    assert_eq!(
        sample["page"][1],
        json!({"component":"FileContent","props":{
            "path":"src/new.ts","text":"const answer = 42;\nconst extra = 1;\n"
        }})
    );
}

#[test]
fn write_page_uses_bounded_input_code_when_saved_text_does_not_fit() {
    let input = json!({"path":"src/new.txt","content":"\"".repeat(150) + "\n"});
    let mut sample = capture_with_setup("write", "write-clipped", input, |_, _| {});
    assert_eq!(sample["detail"]["savedText"], sample["input"]["content"]);
    let detail = sample["detail"].take();
    let mut without_preview = detail.as_object().unwrap().clone();
    without_preview.remove("savedText");
    let limit = cortexkit_role_tool_display::canonical_body(&without_preview)
        .unwrap()
        .len();
    sample["detail"] = records::cut_detail(detail, limit).unwrap();
    assert_eq!(sample["detail"], json!(without_preview));
    render_page(&mut sample);
    assert_eq!(
        sample["page"][1],
        json!({"component":"CodeBlock","props":{"codeString":sample["input"]["content"],"maxLines":40}})
    );
}

#[test]
fn patch_failure_page_keeps_each_typed_miss_when_nothing_applies() {
    let sample = patch_failure_sample(
        "full-miss",
        "*** Update File: src/sample.txt\n@@\n-an old exemplar\n+a new example\n\
         *** Update File: src/second.txt\n@@ absent anchor\n-an old example\n+a new example\n",
    );
    assert_eq!(sample["isError"], true);
    let failures = &sample["detail"]["patchFailures"];
    assert_eq!(failures[0]["kind"], "expected_lines");
    assert_eq!(failures[1]["kind"], "context");
    let page = sample["page"].as_array().unwrap();
    let texts: Vec<_> = page
        .iter()
        .filter_map(|node| node["props"]["text"].as_str())
        .collect();
    assert_eq!(
        texts,
        [
            "Not applied",
            "sample.txt",
            "The lines to replace weren’t found.",
            "second.txt",
            "The surrounding lines didn’t match.",
        ]
    );
    let diffs: Vec<_> = page
        .iter()
        .filter(|node| node["component"] == "Diff")
        .collect();
    assert_eq!(diffs.len(), 2);
    assert_eq!(diffs[0]["props"]["hunks"][0]["title"], "Looked for");
    assert_eq!(
        diffs[0]["props"]["hunks"][1]["title"],
        "Closest text in the file · line 1"
    );
    assert_eq!(
        diffs[1]["props"]["hunks"][0]["lines"][0]["text"],
        "absent anchor"
    );
}

#[test]
fn patch_failure_page_notifies_readers_when_a_diagnostic_was_clipped() {
    let sample = patch_failure_sample(
        "clipped-miss",
        &format!(
            "*** Update File: src/sample.txt\n@@\n-an old example\n+a new example\n\
             *** Update File: src/second.txt\n@@\n-{}\n+a new example\n",
            "x".repeat(4097),
        ),
    );
    assert_eq!(sample["detail"]["patchFailures"][0]["truncated"], true);
    assert!(sample["page"].as_array().unwrap().iter().any(|node| {
        node["component"] == "ToolText"
            && node["props"]["text"] == "Only part of the diff was kept."
            && node["props"]["tone"] == "warning"
    }));
}

#[test]
fn patch_failure_page_warns_when_the_size_cut_drops_a_failed_file() {
    let mut sample = capture_with_setup(
        "patch",
        "omitted-failed-file",
        json!({"patchText":format!(
            "*** Begin Patch\n\
             *** Update File: src/sample.txt\n@@ absent anchor\n-an old example\n+a new example\n\
             *** Update File: src/second.txt\n@@\n-{}\n+a new example\n*** End Patch",
            "x".repeat(2048)
        )}),
        |_, _| {},
    );
    let detail = sample["detail"].take();
    assert_eq!(detail["patchFailures"].as_array().unwrap().len(), 2);
    sample["detail"] = records::cut_detail(detail, 1024).unwrap();
    assert_eq!(sample["detail"]["truncated"], true);
    assert_eq!(
        sample["detail"]["patchFailures"].as_array().unwrap().len(),
        1
    );
    assert!(sample["detail"]["patchFailures"][0]
        .get("truncated")
        .is_none());
    render_page(&mut sample);
    assert!(sample["page"].as_array().unwrap().iter().any(|node| {
        node["component"] == "ToolText"
            && node["props"]["text"] == "Only part of the diff was kept."
            && node["props"]["tone"] == "warning"
    }));
}

#[test]
fn patch_failure_page_labels_a_failure_without_a_match_diagnostic() {
    let sample = patch_failure_sample(
        "path-only-failure",
        "*** Update File: src/sample.txt\n@@\n-an old example\n+a new example\n\
         *** Update File: src\n@@\n-old\n+new\n",
    );
    assert_eq!(sample["detail"]["patchFailures"], json!([{"path":"src"}]));
    let page = sample["page"].as_array().unwrap();
    let [.., label, status] = page.as_slice() else {
        panic!("{page:?}")
    };
    assert_eq!(status["component"], "ToolText");
    assert_eq!(status["props"]["text"], "Failed");
    assert_eq!(status["props"]["tone"], "danger");
    assert_eq!(label["props"]["text"], "src");
}

fn samples() -> Vec<Value> {
    let edit =
        |path, old| json!({"path":path,"edits":[{"oldString":old,"newString":"a new example"}]});
    let write = |path| json!({"path":path,"content":"a new example\nsecond line\n"});
    let update = |path, old| format!("*** Update File: {path}\n@@\n-{old}\n+a new example\n");
    let first = update("src/sample.txt", "an old example");
    let second = update("src/second.txt", "an old example");
    let missing = update("src/second.txt", "an absent example");
    let close_miss = update("src/second.txt", "an old exemplar");
    let separated = update("src/long.txt", "an old example")
        + "@@\n-a final example\n+a changed final example\n";
    let patch = |changes| json!({"patchText":format!("*** Begin Patch\n{changes}*** End Patch")});
    let applied = Some("Applied · 1 change · +1 −1");
    let failed = Some(("Failed", "danger"));
    let not_applied = Some(("Not applied", "danger"));
    let cases = [
        (
            "edit",
            "Edit",
            "edit-success",
            edit("src/sample.txt", "an old example"),
            applied,
            None,
            Some("Diff"),
        ),
        (
            "edit",
            "Edit",
            "edit-failed",
            edit("src/missing.txt", "an old example"),
            None,
            failed,
            Some("ToolText"),
        ),
        (
            "edit",
            "Edit",
            "edit-no-match",
            edit("src/sample.txt", "an old exemplar"),
            None,
            failed,
            Some("ToolText"),
        ),
        (
            "write",
            "Write",
            "write-success",
            write("src/new.txt"),
            Some("Applied · 1 change · +2 −0"),
            None,
            Some("FileContent"),
        ),
        (
            "write",
            "Write",
            "write-failed",
            write("src"),
            None,
            failed,
            Some("ToolText"),
        ),
        (
            "patch",
            "Patch",
            "patch-success",
            patch(first.clone()),
            applied,
            None,
            Some("Diff"),
        ),
        (
            "patch",
            "Patch",
            "patch-multiple",
            patch(format!("{first}{second}")),
            Some("Applied · 2 changes · +2 −2"),
            None,
            Some("Diff"),
        ),
        (
            "patch",
            "Patch",
            "patch-separated-hunks",
            patch(separated),
            Some("Applied · 1 change · +2 −2"),
            None,
            Some("Diff"),
        ),
        (
            "patch",
            "Patch",
            "patch-failed",
            json!({"patchText":"not a patch"}),
            None,
            not_applied,
            Some("ToolText"),
        ),
        (
            "patch",
            "Patch",
            "patch-context-mismatch",
            patch(missing.clone()),
            None,
            not_applied,
            Some("ToolText"),
        ),
        (
            "patch",
            "Patch",
            "patch-partial",
            patch(format!("{first}{close_miss}")),
            Some("Partly applied · 1 of 2 changes"),
            None,
            Some("Diff"),
        ),
    ];
    cases
        .into_iter()
        .map(|(tool, title, name, input, subtitle, status, first_body)| {
            let sample = capture(tool, name, input);
            let page = sample["page"].as_array().unwrap();
            assert_eq!(page[0]["component"], "CardHeader", "{name}: {page:?}");
            assert_eq!(page[0]["props"]["title"], title, "{name}");
            assert_eq!(page[0]["props"]["subtitle"].as_str(), subtitle, "{name}");
            let body = if let Some((text, tone)) = status {
                assert_eq!(page[1]["component"], "ToolText", "{name}: {page:?}");
                assert_eq!(page[1]["props"]["text"], text, "{name}");
                assert_eq!(page[1]["props"]["tone"], tone, "{name}");
                &page[2..]
            } else {
                &page[1..]
            };
            assert_eq!(
                body.first().and_then(|block| block["component"].as_str()),
                first_body,
                "{name}: {body:?}"
            );
            if name == "patch-multiple" {
                // Each file's Diff names its file; no separate label is drawn.
                assert!(body.iter().all(|block| block["component"] == "Diff"));
                let paths: Vec<_> = body
                    .iter()
                    .map(|block| block["props"]["path"].as_str())
                    .collect();
                assert_eq!(paths, [Some("src/sample.txt"), Some("src/second.txt")]);
            } else if name == "write-success" {
                assert_eq!(body.len(), 1, "{body:?}");
                assert_eq!(body[0]["props"]["path"], "src/new.txt");
                assert_eq!(body[0]["props"]["text"], "a new example\nsecond line\n");
            } else if name == "write-failed" {
                // Nothing was written, so the page keeps the requested content
                // as code rather than presenting it as the file.
                assert_eq!(body.len(), 2, "{body:?}");
                assert_eq!(body[1]["component"], "CodeBlock");
            } else if name == "edit-no-match" {
                assert_eq!(body.len(), 2, "{body:?}");
                assert_eq!(body[1]["component"], "Diff");
                assert_eq!(body[1]["props"]["hunks"][0]["title"], "Looked for");
                assert_eq!(
                    body[1]["props"]["hunks"][1]["title"],
                    "Closest text in the file · line 1"
                );
            } else if name == "patch-context-mismatch" {
                assert_eq!(body.len(), 3, "{body:?}");
                assert_eq!(body[0]["props"]["text"], "second.txt");
                assert_eq!(
                    body[1]["props"]["text"],
                    "The lines to replace weren’t found."
                );
                assert!(body[1]["props"].get("tone").is_none());
                assert_eq!(body[2]["component"], "Diff");
                assert_eq!(body[2]["props"]["hunks"][0]["title"], "Looked for");
                assert_eq!(
                    body[2]["props"]["hunks"][0]["lines"][0]["text"],
                    "an absent example"
                );
            } else if name == "patch-partial" {
                assert_eq!(body.len(), 4, "{body:?}");
                assert_eq!(body[0]["component"], "Diff");
                assert_eq!(body[0]["props"]["path"], "src/sample.txt");
                assert_eq!(body[1]["props"]["text"], "second.txt");
                assert_eq!(
                    body[2]["props"]["text"],
                    "The lines to replace weren’t found."
                );
                assert!(body[2]["props"].get("tone").is_none());
                let hunks = &body[3]["props"]["hunks"];
                assert_eq!(hunks[0]["title"], "Looked for");
                assert_eq!(hunks[0]["lines"][0]["text"], "an old exemplar");
                assert_eq!(hunks[1]["title"], "Closest text in the file · line 1");
                assert_eq!(hunks[1]["lines"][0]["text"], "an old example");
                assert!(hunks[1]["lines"][0]["marks"].is_array());
            }
            let reason = match name {
                "edit-no-match" => Some("The lines to replace weren’t found."),
                "edit-failed" => Some("The file doesn’t exist."),
                "write-failed" => Some("That path is a folder."),
                "patch-failed" => Some("The patch couldn’t be read."),
                _ => None,
            };
            if let Some(reason) = reason {
                assert_eq!(body[0]["props"]["text"], reason);
                assert!(body[0]["props"].get("tone").is_none());
            }
            if tool == "patch" {
                for block in body
                    .iter()
                    .filter(|block| block["component"] == "Diff")
                    .filter(|block| block["props"]["hunks"][0]["title"] != "Looked for")
                {
                    let hunks = block["props"]["hunks"].as_array().unwrap();
                    // Only a page about two or more files names each Diff's
                    // file; a one-file page's heading already names it.
                    let names_file = matches!(name, "patch-multiple" | "patch-partial");
                    assert_eq!(
                        block["props"].get("path").is_some(),
                        names_file,
                        "{name}: {block}"
                    );
                    let starts: Vec<_> = hunks
                        .iter()
                        .map(|hunk| {
                            assert!(hunk["lines"].as_array().unwrap().iter().all(|line| {
                                !line["text"].as_str().unwrap().starts_with("@@ ")
                            }));
                            (
                                hunk["oldStart"].as_u64().unwrap(),
                                hunk["newStart"].as_u64().unwrap(),
                            )
                        })
                        .collect();
                    if name == "patch-separated-hunks" {
                        assert_eq!(starts, [(1, 1), (9, 9)]);
                        assert_eq!(hunks[0]["lines"][4]["text"], "context");
                    } else {
                        assert_eq!(starts, [(1, 1)], "{name}");
                    }
                }
            }
            sample
        })
        .collect()
}

fn encoded() -> String {
    format!("{}\n", serde_json::to_string_pretty(&samples()).unwrap())
}

#[test]
fn file_page_samples_match_handlers_and_templates() {
    let actual = encoded();
    let path = crate::test_support::manifest_dir().join(FIXTURE);
    let expected = std::fs::read_to_string(path).unwrap();
    assert_eq!(
        actual, expected,
        "regenerate_file_page_samples is an ignored test"
    );
}

#[test]
#[ignore = "recaptures native file-handler replies and evaluated tool pages"]
fn regenerate_file_page_samples() {
    let path = crate::test_support::manifest_dir().join(FIXTURE);
    std::fs::write(path, encoded()).unwrap();
}
