use super::*;
use crate::subc::rich_ui::display::tests::file_page_samples;
use crate::subc::rich_ui::records::fields::with_root_computer_for_test;

const INVENTED_COMPUTER: &str = "0123456789abcdef0123456789abcdef";

pub(super) fn evaluated(tool: &str, mut sample: Value) -> Value {
    let pin = read_side_pin(tool).unwrap();
    let manifest = view(pin).unwrap();
    let tree = checker::evaluate(
        tool,
        &manifest.template["page"],
        &manifest.record_schema,
        &manifest.tool.as_ref().unwrap().input_schema,
        &sample,
        Profile::ToolPage,
    );
    sample["tool"] = json!(tool);
    sample["page"] = json!(tree
        .blocks
        .iter()
        .map(file_page_samples::component)
        .collect::<Vec<_>>());
    sample
}

fn record(project: &Project, tool: &'static str, input: Value) -> Recorded {
    let recorded = project.call(tool, tool, input, row("", None, ""));
    assert!(!recorded.is_error, "{tool}: {}", recorded.reply);
    recorded
}

fn opens(page: &Value) -> Vec<&str> {
    page["page"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|node| {
            node["props"]["rows"]
                .as_array()
                .or_else(|| node["props"]["groups"].as_array())
                .into_iter()
                .flatten()
                .filter_map(|row| row["open"].as_str())
        })
        .collect()
}

#[test]
fn file_open_pages_keep_raw_paths_and_old_pages_keep_their_output() {
    let root = "/example/project";
    let text = "Sample result";
    for path in [
        "src/a reed # %:copy.rs",
        "/else/a reed # %:copy.rs",
        r"C:\Else\a reed # %.rs",
    ] {
        let open = format!("file:{path}");
        for (tool, input, mut detail) in [
            ("read", json!({"path":path}), json!({"path":path})),
            (
                "grep",
                json!({"pattern":"reed"}),
                json!({"files":[{"path":path,"hits":[{"line":7,"text":"reed","spans":[[0,4]]}]}]}),
            ),
            (
                "search",
                json!({"query":"reed"}),
                json!({"files":[{"path":path,"results":[{"startLine":7,"snippet":"reed","match":"words"}]}]}),
            ),
            ("glob", json!({"pattern":"*.rs"}), json!({"names":[path]})),
            (
                "outline",
                json!({"target":path}),
                json!({"targets":[{"files":[{"path":path,"status":"shown","symbols":[{"name":"reed","label":"  .fn reed()","startLine":7,"endLine":12,"line":7}]}]}]}),
            ),
            (
                "zoom",
                json!({"batch":[{"target":path,"symbols":"reed"}]}),
                json!({"targets":[{"requested":["reed"],"files":[{"path":path,"status":"shown","symbols":[{"name":"reed","startLine":7}]}]}]}),
            ),
        ] {
            let record = json!({"outcome":"success","readKind":"text","targetCount":1});
            let sample = json!({"input":input,"record":record,"detail":detail,"output":text});
            let old = evaluated(tool, sample.clone());
            assert!(opens(&old).is_empty(), "{tool}: {old}");
            assert_eq!(
                old["page"],
                evaluated(tool, json!({"input":input,"record":record,"output":text}))["page"],
                "{tool}"
            );
            detail["root"] = json!(root);
            let new = evaluated(
                tool,
                json!({"input":input,"record":record,"detail":detail,"output":text}),
            );
            assert_eq!(
                opens(&new),
                vec![open.as_str(); if tool == "zoom" { 2 } else { 1 }],
                "{tool}: {new}"
            );
            let code = |page: &Value| {
                page["page"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|node| node["props"]["codeString"] == text)
            };
            assert!(code(&old));
            assert!(code(&new), "older detail must not hide the output: {tool}");
            detail["wholeOutput"] = json!(true);
            let whole = evaluated(
                tool,
                json!({"input":input,"record":record,"detail":detail,"output":text}),
            );
            assert_eq!(code(&whole), matches!(tool, "read" | "zoom"));
            if tool == "outline" {
                let rows = new["page"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|node| node["props"]["rows"].as_array())
                    .unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["label"], "  .fn reed()");
                assert_eq!(rows[0]["detail"], "7–12");
            }
            detail["truncated"] = json!(true);
            let cut = evaluated(
                tool,
                json!({"input":input,"record":record,"detail":detail,"output":text}),
            );
            assert!(code(&cut), "{tool}: {cut}");
        }
    }
}

#[test]
fn file_open_pages_do_not_link_remote_or_revision_results() {
    for tool in ["outline", "zoom"] {
        for (path, revision) in [
            ("https://example.test/a.rs", false),
            ("issue://demo/marsh/7", false),
            ("pr://demo/marsh/7", false),
            ("a.rs", true),
        ] {
            let input = if tool == "outline" {
                json!({"target":path})
            } else {
                json!({"batch":[{"target":path,"symbols":"reed"}]})
            };
            let page = evaluated(
                tool,
                json!({"input":input,"record":{"outcome":"success"},"detail":{"root":"/example/project","isRevision":revision,"targets":[{"files":[{"path":path,"status":"shown","symbols":[{"name":"reed","startLine":7}]}]}]}}),
            );
            assert!(opens(&page).is_empty(), "{tool}: {page}");
            assert!(page["page"]
                .as_array()
                .unwrap()
                .iter()
                .any(|node| node["props"]["rows"][0]["line"] == 7));
        }
    }
}

#[test]
fn glob_does_not_repeat_the_name_of_an_exact_match_in_the_header() {
    let sample = evaluated(
        "glob",
        json!({
            "input":{"pattern":"notes.txt"}, "record":{"outcome":"success","shownNames":1,"totalNames":1},
            "detail":{"root":"/example/project","names":["notes.txt"],"wholeOutput":true}, "output":"notes.txt"
        }),
    );
    assert!(opens(&sample).is_empty(), "{sample}");
    assert_eq!(sample["page"][0]["props"]["title"], "notes.txt");
    assert_eq!(sample["page"].as_array().unwrap().len(), 2, "{sample}");
}

#[test]
#[ignore = "writes evaluated file-page samples for app review"]
fn record_file_open_pages() {
    let directory =
        std::env::var_os("AFT_FILE_OPEN_PAGES_OUT").expect("choose an output directory");
    let directory = Path::new(&directory);
    std::fs::create_dir_all(directory).unwrap();
    let project = Project::with_files(|root| {
        let notes = root.join("field-notes");
        std::fs::create_dir(&notes).unwrap();
        for name in ["alder.txt", "birch.txt", "cypress.txt"] {
            std::fs::write(notes.join(name), "waterline near the footpath\n").unwrap();
        }
        let flooded = root.join("flood-log");
        std::fs::create_dir(&flooded).unwrap();
        std::fs::write(flooded.join("alder.txt"), "waterline near the footpath\n").unwrap();
        std::fs::write(
            flooded.join("birch.txt"),
            format!(
                "waterline rising {}\n",
                "beyond the wooden footpath ".repeat(36)
            ),
        )
        .unwrap();
    });
    for (tool, input) in [
        ("read", json!({"path":"src/display.rs"})),
        ("grep", json!({"pattern":"fn ","path":"src"})),
        ("glob", json!({"pattern":"**/*.rs","path":"src"})),
        ("search", json!({"query":"retire","path":"src"})),
        ("outline", json!({"target":"src/display.rs"})),
        (
            "zoom",
            json!({"batch":[{"target":"src/display.rs","symbols":"retire"}]}),
        ),
    ] {
        let mut sample =
            with_root_computer_for_test((tool != "read").then_some(INVENTED_COMPUTER), || {
                record(&project, tool, input).sample()
            });
        let sample = normalize_sample(tool, &mut sample);
        assert!(!opens(&sample).is_empty(), "{tool}: {sample}");
        write_json(&directory.join(format!("{tool}.json")), &sample);
    }
    for (tool, input) in [
        (
            "edit",
            json!({"path":"src/sample.txt","edits":[{"oldString":"an old example","newString":"a new example"}]}),
        ),
        (
            "write",
            json!({"path":"src/new.txt","content":"a new example\n"}),
        ),
        (
            "patch",
            json!({"patchText":"*** Begin Patch\n*** Update File: src/sample.txt\n@@\n-an old example\n+a new example\n*** End Patch"}),
        ),
    ] {
        let mut sample = with_root_computer_for_test(Some(INVENTED_COMPUTER), || {
            file_page_samples::capture(tool, "file-page-example", input)
        });
        if sample.get("detail").is_none() {
            sample["detail"] = Value::Null;
        }
        let name = if tool == "patch" { "apply_patch" } else { tool };
        write_json(&directory.join(format!("{name}.json")), &sample);
    }
    for (name, tool, input, limit) in [
        (
            "grep-three-files",
            "grep",
            json!({"pattern":"waterline","path":"field-notes"}),
            None,
        ),
        (
            "grep-cut-detail",
            "grep",
            json!({"pattern":"waterline","path":"flood-log"}),
            Some(512),
        ),
        (
            "outline-folder",
            "outline",
            json!({"target":"src","files":true}),
            None,
        ),
    ] {
        let run = || {
            with_root_computer_for_test(Some(INVENTED_COMPUTER), || {
                record(&project, tool, input).sample()
            })
        };
        let mut sample = if let Some(limit) = limit {
            with_detail_byte_limit_for_test(limit, run)
        } else {
            run()
        };
        let sample = normalize_sample(tool, &mut sample);
        if limit.is_some() {
            assert_eq!(sample["detail"]["truncated"], true, "{sample}");
        }
        write_json(&directory.join(format!("{name}.json")), &sample);
    }
    let outside = tempfile::tempdir().unwrap();
    let basename = "field note # %:copy.txt";
    let path = outside.path().join(basename);
    std::fs::write(&path, "the red gate is open\n").unwrap();
    let path = path.canonicalize().unwrap();
    let _route =
        crate::access_policy::ask_route_guard(Some(crate::access_policy::AskRoute::Consent {
            once: vec![crate::access_policy::AccessGrant {
                path: path.clone(),
                kind: crate::access_policy::GrantKind::File,
                operation: crate::access_policy::AccessOperation::Read,
            }],
            launch: None,
        }));
    let mut sample = with_root_computer_for_test(Some(INVENTED_COMPUTER), || {
        record(&project, "read", json!({"path":path})).sample()
    });
    assert!(sample["detail"]["absolutePath"].is_string(), "{sample}");
    let invented = json!(format!("/sample/shared/{basename}"));
    sample["detail"]["absolutePath"] = invented.clone();
    sample["record"]["absolutePath"] = invented.clone();
    sample["input"]["path"] = invented;
    if let Some(output) = sample["output"].as_str() {
        sample["output"] = json!(output.replace(
            path.to_str().unwrap(),
            &format!("/sample/shared/{basename}")
        ));
    }
    write_json(
        &directory.join("read-outside-project.json"),
        &normalize_sample("read", &mut sample),
    );
    println!("Wrote 13 evaluated file pages");
}

fn normalize_sample(tool: &str, sample: &mut Value) -> Value {
    assert!(sample["record"]["root"].is_string(), "{tool}: {sample}");
    sample["record"]["root"] = json!("/sample/marsh-survey");
    sample["detail"]["root"] = json!("/sample/marsh-survey");
    sample["record"]["durationMs"] = json!(0);
    evaluated(tool, sample.clone())
}

#[test]
#[ignore = "measures the publication bytes on the repository checkout"]
fn measure_file_open_pages() {
    let path = Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("../..")
        .canonicalize()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ctx = crate::subc::test_support::inspect_context(&path);
    ctx.update_config(|config| {
        config.storage_dir = Some(dir.path().into());
        config.indexes.trigram = true;
        config.indexes.semantic = false;
    });
    // The sample calls use the text index; building the entire call graph is unnecessary.
    aft_engine::test_bridge::display_data::data_layer::surfaces::serve_text_only_for_test(&ctx);
    let project = Project {
        dir,
        root: aft_engine::path_identity::ProjectRootId::from_path(&path).unwrap(),
        ctx,
    };
    let folder = "crates/aft-subc/src/subc/rich_ui";
    let record_path = "crates/aft-subc/src/subc/rich_ui/records.rs";
    let fields_path = "crates/aft-subc/src/subc/rich_ui/records/fields.rs";
    for (name, tool, input) in [
        (
            "grep-records",
            "grep",
            json!({"pattern":"fit_record","path":folder}),
        ),
        (
            "grep-detail",
            "grep",
            json!({"pattern":"omittedItems","path":folder}),
        ),
        (
            "search-canonical",
            "search",
            json!({"query":"canonical_body","path":folder}),
        ),
        (
            "search-publication",
            "search",
            json!({"query":"with_file_origin","path":folder}),
        ),
        (
            "glob-rust",
            "glob",
            json!({"pattern":"**/*.rs","path":folder}),
        ),
        (
            "glob-views",
            "glob",
            json!({"pattern":"**/*.ui","path":"crates/aft-subc/src/subc/tool_views"}),
        ),
        ("outline-records", "outline", json!({"target":record_path})),
        ("outline-fields", "outline", json!({"target":fields_path})),
        (
            "zoom-budget",
            "zoom",
            json!({"batch":[{"target":record_path,"symbols":"cut_detail"}]}),
        ),
        (
            "zoom-record",
            "zoom",
            json!({"batch":[{"target":fields_path,"symbols":["set_file_origin","take_file_origin"]}]}),
        ),
    ] {
        let call = with_root_computer_for_test(Some(INVENTED_COMPUTER), || {
            project.call(name, tool, input, row("", None, ""))
        });
        assert!(!call.is_error, "{name}: {}", call.reply);
        let (detail, frame) = call
            .bodies
            .iter()
            .zip(&call.frames)
            .find_map(|((kind, body), (_, frame))| {
                (*kind == DisplayKind::Detail).then_some((body, frame))
            })
            .expect("file page publishes a detail");
        let bytes = cortexkit_role_tool_display::canonical_body(detail.as_object().unwrap())
            .unwrap()
            .len();
        assert!(bytes <= 32 * 1024, "{name}: {bytes} bytes");
        let record = call.body(DisplayKind::Record);
        let record = record.as_object().unwrap();
        let mut previous = record.clone();
        for field in ["root", "root_computer", "absolutePath", "absoluteFolder"] {
            previous.remove(field);
        }
        let record_delta = cortexkit_role_tool_display::canonical_body(record)
            .unwrap()
            .len()
            - cortexkit_role_tool_display::canonical_body(&previous)
                .unwrap()
                .len();
        println!(
            "{name}: {bytes} detail body bytes + {record_delta} record bytes = {} added body bytes ({} detail frame bytes)",
            bytes + record_delta, frame.len()
        );
    }
}
