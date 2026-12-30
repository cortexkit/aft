use super::*;
use crate::subc::rich_ui::display::tests::file_page_samples;
use crate::subc::rich_ui::records::fields::with_root_computer_for_test;

const INVENTED_COMPUTER: &str = "0123456789abcdef0123456789abcdef";

fn evaluated(tool: &str, mut sample: Value) -> Value {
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
                json!({"targets":[{"files":[{"path":path,"status":"shown","symbols":[{"name":"reed","startLine":7,"line":7}]}]}]}),
            ),
            (
                "zoom",
                json!({"batch":[{"target":path,"symbols":"reed"}]}),
                json!({"targets":[{"requested":["reed"],"files":[{"path":path,"status":"shown","symbols":[{"name":"reed","startLine":7}]}]}]}),
            ),
        ] {
            let record = json!({"outcome":"success","readKind":"text"});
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
                vec![
                    open.as_str();
                    if matches!(tool, "outline" | "zoom") {
                        2
                    } else {
                        1
                    }
                ],
                "{tool}: {new}"
            );
            assert_eq!(
                new["page"].as_array().unwrap().last().unwrap()["props"]["codeString"],
                text
            );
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
#[ignore = "writes evaluated file-page samples for app review"]
fn record_file_open_pages() {
    let directory =
        std::env::var_os("AFT_FILE_OPEN_PAGES_OUT").expect("choose an output directory");
    let directory = Path::new(&directory);
    std::fs::create_dir_all(directory).unwrap();
    let project = Project::new();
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
        assert!(sample["record"]["root"].is_string(), "{tool}: {sample}");
        sample["record"]["root"] = json!("/sample/marsh-survey");
        sample["detail"]["root"] = json!("/sample/marsh-survey");
        sample["record"]["durationMs"] = json!(0);
        let sample = evaluated(tool, sample);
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
    println!("Wrote 9 evaluated file pages");
}

#[test]
#[ignore = "measures the publication bytes on the repository checkout"]
fn measure_file_open_pages() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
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
    aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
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
        println!(
            "{name}: {bytes} detail body bytes; {} detail frame bytes",
            frame.len()
        );
    }
}
