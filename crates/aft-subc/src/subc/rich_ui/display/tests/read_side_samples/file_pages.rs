use super::*;
use crate::subc::rich_ui::display::tests::file_page_samples;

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
        let mut sample = record(&project, tool, input).sample();
        assert!(sample["record"]["root"].is_string(), "{tool}: {sample}");
        sample["record"]["root"] = json!("/sample/marsh-survey");
        sample["detail"]["root"] = json!("/sample/marsh-survey");
        sample["record"]["durationMs"] = json!(0);
        write_json(
            &directory.join(format!("{tool}.json")),
            &evaluated(tool, sample),
        );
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
        let mut sample = file_page_samples::capture(tool, "file-page-example", input);
        if sample.get("detail").is_none() {
            sample["detail"] = Value::Null;
        }
        let name = if tool == "patch" { "apply_patch" } else { tool };
        write_json(&directory.join(format!("{name}.json")), &sample);
    }
    println!("Wrote 9 evaluated file pages");
}
