use super::*;
use crate::protocol::RawRequest;
use crate::subc::tool_views::{checker, legacy_pins, view};
use occipital_lang::{Profile, TreeNode, TreeValue};

const FIXTURE: &str = "../aft/tests/fixtures/tool_views/file-page-samples.json";

pub(super) fn capture(tool: &str, name: &str, input: Value) -> Value {
    let mut sample = capture_with_setup(tool, name, input, |_, _| {});
    render_page(&mut sample);
    sample
}

pub(super) fn capture_with_setup(
    tool: &str,
    name: &str,
    input: Value,
    setup: impl FnOnce(&std::path::Path, &crate::context::AppContext),
) -> Value {
    let pin = legacy_pins()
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
    if sample["record"].get("root").is_some() {
        sample["record"]["root"] = json!("/sample/marsh-survey");
    }
    if sample["detail"].get("root").is_some() {
        sample["detail"]["root"] = json!("/sample/marsh-survey");
    }
    sample
}

fn render_page(sample: &mut Value) {
    let tool = sample["tool"].as_str().unwrap();
    let name = sample["name"].as_str().unwrap();
    let pin = legacy_pins()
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

pub(super) fn component(node: &TreeNode) -> Value {
    match node {
        TreeNode::Component {
            name,
            props,
            children,
            ..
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
                    b"#!/bin/sh\ncat >/dev/null\nprintf 'const answer = 42;\nconst extra = 1;\n'\n",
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
        sample["page"].as_array().unwrap().last().unwrap(),
        &json!({"component":"FileContent","props":{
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
        sample["page"].as_array().unwrap().last().unwrap(),
        &json!({"component":"CodeBlock","props":{"codeString":sample["input"]["content"]}})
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

const TWO_MISSES: &str = "*** Begin Patch\n\
    *** Update File: one.txt\n@@\n-old\n+new\n@@\n-absent\n+new\n\
    *** Update File: two.txt\n@@ a missing anchor with enough text to exceed the remaining hunk budget\n-other\n+new\n\
    *** End Patch";
const AMBIGUOUS: &str =
    "*** Begin Patch\n*** Update File: ambiguous.txt\n@@\n-target\n+new\n*** End Patch";

fn capture_file_failure(
    tool: &str,
    name: &str,
    input: Value,
    prior_miss_bytes: usize,
) -> (Value, [String; 2]) {
    use crate::subc::{control_flags, route_key, wire, BindTrust, PROTOCOL_VERSION};
    use cortexkit_role_tool_display::{
        schema::{validate_detail, validate_record},
        validate_write, DisplayWrite,
    };

    let f = fixture_with_call(tool, name, None, input.clone());
    let root = f._dir.path();
    let ctx = crate::subc::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(root.into());
        config.storage_dir = Some(root.join("storage"));
        config.format_on_edit = false;
    });
    std::fs::write(root.join("one.txt"), "old\n").unwrap();
    std::fs::write(root.join("two.txt"), "other\n").unwrap();
    std::fs::write(root.join("ambiguous.txt"), "  target\nother\n\ttarget\n").unwrap();
    {
        let mut capture = f.capture.lock().unwrap();
        assert!(!capture.uses_read_side());
        capture.patch_miss_bytes = prior_miss_bytes;
    }
    let request: RawRequest = serde_json::from_value(if tool == "edit" {
        json!({"id":name,"command":"batch","file":root.join("one.txt"),"edits":input["edits"]})
    } else {
        json!({"id":name,"command":"apply_patch","patch_text":input["patchText"]})
    })
    .unwrap();
    let _active = enter(Some(&f.key));
    let response = if tool == "edit" {
        crate::commands::batch::handle_batch(&request, &ctx)
    } else {
        crate::commands::apply_patch::handle_apply_patch(&request, &ctx)
    };
    assert!(!response.success, "{response:?}");
    handler_ready(Some(&f.key), &response);
    f.capture.lock().unwrap().processing_ms = 0;
    reply(&f.key, false, true, response.data["code"].as_str());

    let writes = publications();
    let [record, detail] = writes.as_slice() else {
        panic!(
            "expected one record and one detail, got {} publications",
            writes.len()
        );
    };
    assert_eq!(record.kind, DisplayKind::Record);
    assert_eq!(detail.kind, DisplayKind::Detail);
    validate_record(record.body.as_object().unwrap(), &records::files_schema()).unwrap();
    validate_detail(detail.body.as_object().unwrap()).unwrap();
    for publication in &writes {
        let pin = &publication.identity.schema_pin;
        assert!(legacy_pins().any(|legacy| legacy == pin));
        let write = DisplayWrite::new(
            Principal::Direct,
            name,
            publication.kind.clone(),
            pin,
            records::object(publication.body.clone()),
        );
        validate_write(&write, &crate::subc::rich_ui::outbox::ceilings()).unwrap();
        let mut diagnostic = publication.body.clone();
        let origin = diagnostic.as_object_mut().unwrap().remove("root").unwrap();
        assert_eq!(
            origin,
            aft_tools::capture::native_path(&f.capture.lock().unwrap().root).unwrap()
        );
        assert!(!diagnostic.to_string().contains(root.to_str().unwrap()));
    }

    let format = crate::subc_format::FormatContext::from_tool_call(tool, &input, root);
    let result = crate::run_tool_call::finish_tool_call_response(
        tool,
        &format,
        response,
        false,
        Some(&|response, text| {
            crate::response_finalize::finalize_tool_response(
                response, text, &ctx, name, tool, false,
            );
        }),
        None,
    );
    let replies = [false, true].map(|tool_result_body| {
        let mut frame = wire::build_tool_response_frame(
            PROTOCOL_VERSION,
            route_key(1, 1),
            1,
            control_flags(),
            &result,
            wire::ToolResponsePolicy {
                output_scope: None,
                trust: BindTrust::FirstParty,
                tool_result_body,
                model_only: false,
                codemode: false,
                harness_display: None,
            },
        )
        .unwrap();
        frame.project_tool_result().unwrap();
        let mut bytes = String::from_utf8(frame.frame.body).unwrap();
        // The reply can name the fixture root in native paths or in
        // forward-slash display paths. Keep every other wire byte intact.
        let canonical = std::fs::canonicalize(root).unwrap();
        for path in [
            crate::path_identity::normalize_path(&canonical),
            canonical,
            root.to_path_buf(),
        ] {
            let prefix = format!("{}{}", path.display(), std::path::MAIN_SEPARATOR);
            let replace_prefix = |wire: &str, prefix: &str| {
                let escaped = serde_json::to_string(prefix).unwrap();
                wire.replace(&escaped[1..escaped.len() - 1], "<project>/")
            };
            bytes = replace_prefix(&bytes, &prefix);
            #[cfg(windows)]
            {
                bytes = replace_prefix(&bytes, &prefix.replace('\\', "/"));
            }
        }
        assert!(!bytes.contains("hunkIndex"));
        bytes
    });
    let mut diagnostic = detail.body.clone();
    diagnostic.as_object_mut().unwrap().remove("root");
    diagnostic.as_object_mut().unwrap().remove("root_computer");
    (diagnostic, replies)
}

fn legacy_patch_failures(detail: &Value, budget_exhausted: bool) -> Value {
    let entries = detail["patchFailures"].as_array().unwrap();
    let [first, second] = entries.as_slice() else {
        panic!("expected two failures, got {entries:?}");
    };
    assert_eq!(first["hunkIndex"], 1, "the second chunk of the first block");
    assert_eq!(second["hunkIndex"], 0, "the first chunk of the next block");
    assert_eq!(first["kind"], "expected_lines");
    assert_eq!(second["kind"], "context");
    assert!(first["hunks"].is_array());
    if budget_exhausted {
        assert!(second.get("hunks").is_none());
        assert_eq!(second["truncated"], true);
    } else {
        assert!(second["hunks"].is_array());
    }
    let mut legacy = detail.clone();
    for entry in legacy["patchFailures"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("hunkIndex");
    }
    legacy
}

fn assert_indexed_boundary_cut(indexed: &Value, legacy: &Value) {
    use cortexkit_role_tool_display::{
        canonical_body, schema::validate_detail, validate_write, DisplayWrite,
    };

    let size = |body: &Value| canonical_body(body.as_object().unwrap()).unwrap().len();
    let limit = size(legacy);
    assert!(size(indexed) > limit);
    with_detail_byte_limit_for_test(limit as u64, || {
        let limit = detail_byte_limit() as usize;
        assert_eq!(
            records::cut_detail(legacy.clone(), limit).as_ref(),
            Some(legacy)
        );
        let cut = records::cut_detail(indexed.clone(), limit).expect("keep the cut detail");
        assert!(size(&cut) <= limit);
        assert_eq!(cut["truncated"], true);
        assert_eq!(cut["omittedItems"], 1);
        assert_eq!(cut["patchFailureCount"], 2);
        assert_eq!(cut["patchFileCount"], 2);
        assert_eq!(cut["patchFailures"], json!([indexed["patchFailures"][0]]));
        validate_detail(cut.as_object().unwrap()).unwrap();
        let pin = legacy_pins()
            .find(|pin| pin.starts_with("tp1:apply_patch:"))
            .unwrap();
        let write = DisplayWrite::new(
            Principal::Direct,
            "cut-indexed-misses",
            DisplayKind::Detail,
            pin,
            records::object(cut),
        );
        validate_write(&write, &crate::subc::rich_ui::outbox::ceilings()).unwrap();
    });
}

#[test]
fn patch_failure_wire_and_detail_goldens() {
    let edit = json!({"path":"one.txt","edits":[
        {"oldString":"old","newString":"new"},
        {"oldString":"absent","newString":"new"},
    ]});
    // The legacy detail bytes and the BLAKE3 digests of the legacy and negotiated
    // daemon replies were captured before patchFailures entries gained hunkIndex.
    for (tool, name, input, prior_miss_bytes, expected_detail, expected_wire) in [
        (
            "apply_patch",
            "indexed-misses",
            json!({"patchText":TWO_MISSES}),
            0,
            r#"{"schema":"aft/files-detail/1","revision":1,"files":[],"patchFailureCount":2,"patchFileCount":2,"patchFailures":[{"kind":"expected_lines","hunks":[{"title":"Looked for","lines":[{"kind":"plain","text":"absent"}]}],"path":"one.txt"},{"kind":"context","hunks":[{"title":"Looked for","lines":[{"kind":"plain","text":"a missing anchor with enough text to exceed the remaining hunk budget"}]}],"path":"two.txt"}]}"#,
            [
                "2eab5caae51b01b7ce8a4f2fed50cdddb689c36d30fc13e6d982b1aee094c277",
                "7cec137acd97521de2ab37a55de2487cc87fb0b2286c48a6229cdbbee24b8af0",
            ],
        ),
        (
            "apply_patch",
            "budgeted-misses",
            json!({"patchText":TWO_MISSES}),
            // Leave space for the first preview, but not the second.
            crate::edit::DIFF_RESPONSE_BUDGET - 100,
            r#"{"schema":"aft/files-detail/1","revision":1,"files":[],"patchFailureCount":2,"patchFileCount":2,"patchFailures":[{"kind":"expected_lines","hunks":[{"title":"Looked for","lines":[{"kind":"plain","text":"absent"}]}],"path":"one.txt"},{"kind":"context","truncated":true,"path":"two.txt"}]}"#,
            [
                "94c7421f8419cda1a8fd6c503bdd42c04e440f31c7c2b7b3015aa745e5407401",
                "7db013323edc84ba6b5d0c7061ac4b751d59c666e5ae3ad2ef82e6797d674053",
            ],
        ),
        (
            "apply_patch",
            "ambiguous-miss",
            json!({"patchText":AMBIGUOUS}),
            0,
            r#"{"schema":"aft/files-detail/1","revision":1,"files":[],"patchFailureCount":1,"patchFileCount":1,"patchFailures":[{"path":"ambiguous.txt"}]}"#,
            [
                "4b48a7d6db5e0c06316fab780d46fe044f5c1f7696f96b0313b487c147b6ff53",
                "5ae4858ed7157736793285113be968412ce24e34fc061bae2bb8dee35bcd0374",
            ],
        ),
        (
            "apply_patch",
            "parse-error",
            json!({"patchText":"not a patch"}),
            0,
            r#"{"schema":"aft/files-detail/1","revision":1,"files":[],"failureKind":"patch_parse"}"#,
            [
                "b311801600f3e4ef2365fbfa22c88551d84b8c28997afef862fe3db1868b52e6",
                "7827063469be25c446012fc0ee07b11d2b0dddfbad76d4f4b253f2f76f14d40e",
            ],
        ),
        (
            "edit",
            "second-change-no-match",
            edit,
            0,
            r#"{"schema":"aft/files-detail/1","revision":1,"noMatchChange":2,"path":"one.txt","hunks":[{"title":"Looked for","lines":[{"kind":"plain","text":"absent"}]}]}"#,
            [
                "503bb05d2b4cc17e9639a07b2c3fa341faafa25b8a2b4301697db8a5d5396b82",
                "604c694946fb7816c200e54c4a16a02c5d5a0f5c8d8459cdad587d51113d8cf3",
            ],
        ),
    ] {
        let (detail, wire) = capture_file_failure(tool, name, input, prior_miss_bytes);
        for (bytes, expected) in wire.iter().zip(expected_wire) {
            assert_eq!(
                blake3::hash(bytes.as_bytes()).to_hex().as_str(),
                expected,
                "{name}: wire bytes changed: {bytes}"
            );
        }
        let legacy = match name {
            "indexed-misses" | "budgeted-misses" => {
                let legacy = legacy_patch_failures(&detail, prior_miss_bytes != 0);
                if prior_miss_bytes == 0 {
                    assert_indexed_boundary_cut(&detail, &legacy);
                }
                legacy
            }
            _ => detail,
        };
        assert_eq!(
            legacy.to_string(),
            expected_detail,
            "{name}: legacy detail changed"
        );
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
            // The new file list sits alongside the existing diff and diagnostics.
            // Keep checking those blocks independently of the link rows.
            let body: Vec<_> = body
                .iter()
                .filter(|block| block["component"] != "Rows")
                .collect();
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
