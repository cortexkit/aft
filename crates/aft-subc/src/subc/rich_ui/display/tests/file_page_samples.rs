use super::*;
use crate::protocol::RawRequest;
use crate::subc::tool_views::{checker, view, SHIPPED};
use occipital_lang::{Profile, TreeNode, TreeValue};

const FIXTURE: &str = "../aft/tests/fixtures/tool_views/file-page-samples.json";

fn capture(tool: &str, name: &str, input: Value) -> Value {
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
    let _active = enter(Some(&f.key));
    let response = match tool {
        "edit" => crate::commands::batch::handle_batch(&request, &ctx),
        "write" => crate::commands::write::handle_write(&request, &ctx),
        "patch" => crate::commands::apply_patch::handle_apply_patch(&request, &ctx),
        _ => unreachable!(),
    };
    handler_ready(Some(&f.key), &response);
    reply(
        &f.key,
        false,
        !response.success,
        response.data["code"].as_str(),
    );

    let mut sample = json!({"name":name,"tool":tool,"input":input,"isError":!response.success});
    for mut publication in publications() {
        let field = match publication.kind {
            DisplayKind::Record => {
                publication.body["durationMs"] = json!(0);
                "record"
            }
            DisplayKind::Detail => {
                normalize_failure_paths(&mut publication.body, root);
                "detail"
            }
            kind => panic!("{name}: unexpected publication kind {kind:?}"),
        };
        assert!(sample.get(field).is_none(), "{name}: duplicate {field}");
        sample[field] = publication.body;
    }
    assert!(sample["record"].is_object(), "{name}: {response:?}");
    let manifest = view(pin).unwrap();
    let tree = checker::evaluate(
        name,
        &manifest.template["page"],
        &manifest.record_schema,
        &manifest.tool.as_ref().unwrap().input_schema,
        &sample,
        Profile::ToolPage,
    );
    sample["page"] = json!(tree.blocks.iter().map(component).collect::<Vec<_>>());
    sample
}

fn normalize_failure_paths(detail: &mut Value, root: &Path) {
    let Some(failures) = detail
        .get_mut("patchFailures")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for failure in failures {
        // The native reason includes the resolved path. Normalize just the
        // temporary fixture path, not the reason or text the handler reports.
        let relative = failure["path"].as_str().unwrap();
        let path = root.join(relative);
        let canonical = path.canonicalize().unwrap();
        let error = failure["error"]
            .as_str()
            .unwrap()
            .replace(canonical.to_string_lossy().as_ref(), relative)
            .replace(path.to_string_lossy().as_ref(), relative);
        failure["error"] = json!(error);
    }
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

fn samples() -> Vec<Value> {
    let edit =
        |path, old| json!({"path":path,"edits":[{"oldString":old,"newString":"a new example"}]});
    let write = |path| json!({"path":path,"content":"a new example\nsecond line\n"});
    let update = |path, old| format!("*** Update File: {path}\n@@\n-{old}\n+a new example\n");
    let first = update("src/sample.txt", "an old example");
    let second = update("src/second.txt", "an old example");
    let missing = update("src/second.txt", "an absent example");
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
            None,
        ),
        (
            "edit",
            "Edit",
            "edit-no-match",
            edit("src/sample.txt", "an old exemplar"),
            None,
            Some(("No match · 1 change", "danger")),
            Some("Diff"),
        ),
        (
            "write",
            "Write",
            "write-success",
            write("src/new.txt"),
            Some("Applied · 1 change · +2 −0"),
            None,
            Some("CodeBlock"),
        ),
        (
            "write",
            "Write",
            "write-failed",
            write("src"),
            None,
            failed,
            Some("CodeBlock"),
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
            Some("ToolText"),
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
            None,
        ),
        (
            "patch",
            "Patch",
            "patch-context-mismatch",
            patch(missing.clone()),
            None,
            not_applied,
            None,
        ),
        (
            "patch",
            "Patch",
            "patch-partial",
            patch(format!("{first}{missing}")),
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
                let labels: Vec<_> = body
                    .iter()
                    .filter_map(|block| block["props"]["text"].as_str())
                    .collect();
                assert_eq!(labels, ["sample.txt", "second.txt"]);
            } else if name == "edit-no-match" {
                assert_eq!(body.len(), 1, "{body:?}");
                assert_eq!(body[0]["props"]["hunks"][0]["title"], "Looked for");
                assert_eq!(
                    body[0]["props"]["hunks"][1]["title"],
                    "Closest text in the file · line 1"
                );
            } else if name == "patch-partial" {
                assert_eq!(body.len(), 3, "{body:?}");
                assert_eq!(body[1]["props"]["text"], "src/second.txt");
                assert_eq!(body[2]["props"]["tone"], "danger");
                assert_eq!(
                    body[2]["props"]["text"],
                    sample["detail"]["patchFailures"][0]["error"]
                );
            }
            if tool == "patch" {
                for block in body.iter().filter(|block| block["component"] == "Diff") {
                    let hunks = block["props"]["hunks"].as_array().unwrap();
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
