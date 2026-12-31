use std::collections::BTreeMap;

use super::*;
use cortexkit_role_tool_display::RecordSchema;
use occipital_lang::{
    CatalogVersion, CheckContext, Decimal, HostProjection, HostValues, LayoutContext,
    MeasureRevision, Metrics, Network, Placement, Profile, TextStyle, ToolInputs, Tree, TreeNode,
    TreeValue,
};
use occipital_registry::{view as registry, Template};
use serde_json::json;

mod outcomes;
pub(in crate::subc) mod read_side;

const FINISHED_NOTICE: &str = "nv1:aft:bash_finished:1";

fn fixture_json<T: serde::de::DeserializeOwned>(relative: &str) -> T {
    let path = crate::test_support::manifest_dir()
        .join("../aft/tests/fixtures")
        .join(relative);
    let bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|err| panic!("decode {}: {err}", path.display()))
}

#[test]
#[ignore = "exports every served pin for occipital-check and measures its page"]
fn export_occipital_check_inputs() {
    let dir = std::path::Path::new(crate::test_support::manifest_dir())
        .join("../../target/tool-views-check");
    export_occipital_check_inputs_to(&dir);
}

#[test]
fn export_includes_every_served_tool_and_notice_view() {
    let directory = tempfile::tempdir().unwrap();
    export_occipital_check_inputs_to(directory.path());
    for pin in tool_view_pins().chain(notice_view_pins()) {
        let file = directory
            .path()
            .join(format!("{}.json", pin.replace(':', "_")));
        assert!(file.is_file(), "missing export for {pin}");
    }
}

fn export_occipital_check_inputs_to(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    for pin in tool_view_pins().chain(notice_view_pins()) {
        let (input_schema, view, samples) = if let Some(view) = view(pin) {
            let tool = view.tool.as_ref().unwrap();
            let samples = tool_samples(&tool.name, &tool.input_schema, &view.record_schema);
            (tool.input_schema.clone(), json!(view), samples)
        } else {
            let view = notices::view(pin).unwrap();
            // The CLI takes a tool view. A notice has its data in input and does
            // not have a tool record or completion; use an empty record schema.
            let manifest = notice_manifest(&view);
            (
                view.notice.data_schema.clone(),
                manifest,
                notice_samples(pin),
            )
        };
        let filename = format!("{}.json", pin.replace(':', "_"));
        assert!(!samples.is_empty(), "{pin}");
        let schema = serde_json::from_value(view["record_schema"].clone()).unwrap();
        let check = if pin.starts_with("nv1:") {
            registry::check_notice_view
        } else {
            registry::check_view
        };
        let reports = check(&view["template"], &schema, &input_schema).unwrap();
        assert_eq!(reports.len(), 2, "{pin}");
        for report in reports {
            assert!(report.passed(), "{pin}: {report:?}");
            println!(
                "{pin}: {}: passed ({})",
                report.slot,
                report.digest.unwrap()
            );
        }
        for (i, sample) in samples.iter().enumerate() {
            measure_page(
                &filename,
                i + 1,
                &view["template"]["page"],
                &schema,
                &input_schema,
                sample,
            );
        }
        let document = json!({"input_schema":input_schema,"view":view,"samples":samples});
        std::fs::write(dir.join(filename), serde_json::to_vec(&document).unwrap()).unwrap();
    }
}

fn notice_manifest(view: &cortexkit_role_tool_provider::views::NoticeView) -> Value {
    json!({
        "record_schema":{"name":"aft/notice/1", "revision":1, "fields":{}},
        "reads":[], "template":view.template
    })
}

#[test]
fn tool_pages_evaluate_before_call_data_arrives() {
    for pin in tool_view_pins() {
        let manifest = view(pin).unwrap();
        let tool = manifest.tool.as_ref().unwrap();
        let schema = &manifest.record_schema;
        let samples = tool_samples(&tool.name, &tool.input_schema, schema);
        let sample = json!({"input":samples[0]["input"], "callPhase":"running"});
        let page = evaluate(
            pin,
            &manifest.template["page"],
            schema,
            &tool.input_schema,
            &sample,
            Profile::ToolPage,
        );
        assert!(
            matches!(page.blocks.first(), Some(TreeNode::Component { name, .. }) if name.as_str() == "CardHeader"),
            "{pin}: the page should draw its header before call data arrives: {page:?}"
        );
    }
}

#[test]
fn tool_templates_separate_declarations_and_evaluate() {
    for pin in tool_view_pins() {
        let manifest = view(pin).unwrap();
        let tool = manifest.tool.as_ref().unwrap();
        let schema = &manifest.record_schema;
        let reports = registry::check_view(&manifest.template, schema, &tool.input_schema).unwrap();
        assert_eq!(reports.len(), 2, "{pin}");
        for report in reports {
            assert!(report.passed(), "{pin}: {report:?}");
        }
        let samples = tool_samples(&tool.name, &tool.input_schema, schema);
        assert!(!samples.is_empty(), "{pin}");
        for (slot, profile) in [("row", Profile::ToolRow), ("page", Profile::ToolPage)] {
            let source = manifest.template[slot]["source"].as_str().unwrap();
            assert_declaration_spacing(pin, slot, source);
            for sample in &samples {
                evaluate(
                    pin,
                    &manifest.template[slot],
                    schema,
                    &tool.input_schema,
                    sample,
                    profile,
                );
            }
        }
    }
}

fn assert_declaration_spacing(pin: &str, slot: &str, source: &str) {
    let lines: Vec<_> = source.split('\n').collect();
    for (index, line) in lines.iter().enumerate() {
        if !line.starts_with("export const ") {
            continue;
        }
        let next = (index + 1..lines.len()).find(|next| !lines[*next].trim().is_empty());
        let Some(next) = next else { continue };
        if !lines[next].starts_with("export const ") {
            continue;
        }
        assert_eq!(
            next,
            index + 2,
            "{pin}: {slot}: adjacent declarations need exactly one blank line:\n{source}"
        );
        assert_eq!(lines[index + 1], "", "{pin}: {slot}");
    }
}

fn tool_samples(name: &str, schema: &Value, record_schema: &RecordSchema) -> Vec<Value> {
    match name {
        "bash" => bash_samples(schema, record_schema.completion_fields.contains_key("tail")),
        "edit" => {
            let page: Value =
                fixture_json("tool_views/phone-reader-tool-display-v8/01-page-with-call-keys.json");
            let path = &page["result"]["messages"][0]["parts"][1]["input"]["path"];
            let input = if schema["properties"].get("patch").is_some() {
                json!({"patch":format!("[{path}#ABCD]\nPUT 1:\n+new", path = path.as_str().unwrap())})
            } else {
                json!({"path":path,"edits":[{"oldString":"old","newString":"new"}]})
            };
            let hunk = |title: &str| json!({"title":title,"oldStart":1,"newStart":1,"lines":[{"kind":"delete","text":"old"},{"kind":"add","text":"new"}]});
            vec![
                json!({
                    "input":input,
                    "record":{"durationMs":1,"outcome":"held","reason":"consent"},
                    "completion":{"durationMs":12,"heldMs":2000,"outcome":"success","fileCount":1,"modifiedCount":1,"createdCount":0,"deletedCount":0,"movedCount":0,"addedLines":1,"removedLines":1,"path":path},
                    "detail":{"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":path}],"hunks":[hunk("Change 1 · line 1")]},
                }),
                // Two files, each naming its own run of the shared hunks.
                json!({
                    "input":input,
                    "record":{"durationMs":12,"outcome":"success","fileCount":2,"modifiedCount":2,"createdCount":0,"deletedCount":0,"movedCount":0,"addedLines":2,"removedLines":2},
                    "detail":{"schema":"aft/files-detail/1","revision":1,
                        "files":[{"change":"modified","path":path,"firstHunk":0,"hunkCount":1},{"change":"modified","path":"src/other.rs","firstHunk":1,"hunkCount":1}],
                        "hunks":[hunk("Change 1 · line 1"), hunk("Change 2 · line 1")]},
                }),
            ]
        }
        "write" | "patch" | "apply_patch" => {
            let files: BTreeMap<String, Vec<Value>> =
                fixture_json("tool_views/write-and-apply-patch-samples.json");
            let samples = if name == "patch" { "apply_patch" } else { name };
            files[samples].clone()
        }
        name => read_side::samples(name),
    }
}

fn bash_samples(input_schema: &Value, has_tail: bool) -> Vec<Value> {
    let input = json!({"command":"printf ok"});
    let success = json!({"durationMs":8,"outcome":"success","phase":"foreground_finished","outputBytes":3,"endReason":"exited","exitCode":0,"execution":"local"});
    let mut samples = vec![json!({"input":input,"record":success,"output":"ok\n"})];
    // Retained output whose end was cut to fit the detail.
    samples.push(json!({"input":input,"record":success,
        "detail":{"stdout":"first part of the output","stderr":"","truncated":true,"omittedBytes":4096}}));
    samples.extend(outcomes::bash_samples(has_tail));
    let record = json!({"durationMs":8,"outcome":"success","phase":"background_started","taskId":"bash-demo1","outputBytes":0,"execution":"local"});
    let mut completion = json!({"outcome":"error","phase":"background_finished","taskId":"bash-demo1","exitCode":1,"runDurationMs":2400,"outputBytes":3,"endReason":"exited","execution":"local"});
    if has_tail {
        completion["tail"] = json!([
            {"text":"running 12 tests"},
            {"text":"test result: FAILED. 11 passed; 1 failed","tone":"danger"},
        ]);
    }
    samples.push(json!({"input":input,"record":record,"completion":completion}));
    let page: Value =
        fixture_json("tool_views/phone-reader-tool-display-v8/01-page-with-call-keys.json");
    let display: Value = fixture_json("tool_views/phone-reader-tool-display-v8/05-records.json");
    let display_record = &display["result"]["calls"]["ck_ls"];
    samples.push(json!({
        "input":page["result"]["messages"][0]["parts"][0]["input"],
        "record":display_record["record"], "completion":display_record["completion"]
    }));
    if has_tail {
        for sample in [
            fixture_json::<Value>("tool_views/phone-reader-tool-tail-v3/03-records.json"),
            fixture_json::<Value>("tool_views/phone-reader-tool-versions-v2/05-records-grown.json"),
        ] {
            samples.push(json!({"input":{"command":"cargo test"},
                "completion":sample["result"]["calls"]["ck_test"]["completion"]}));
        }
    }
    if requires_bash_description(input_schema) {
        for sample in &mut samples {
            if !sample["input"]["description"].is_string() {
                sample["input"]["description"] = json!("Print the requested test output");
            }
        }
    }
    samples.extend(bash_row_samples_for(input_schema));
    samples
}

fn requires_bash_description(input_schema: &Value) -> bool {
    input_schema["required"]
        .as_array()
        .is_some_and(|fields| fields.iter().any(|field| field == "description"))
}

fn bash_row_samples_for(input_schema: &Value) -> impl Iterator<Item = Value> {
    let required = requires_bash_description(input_schema);
    bash_row_samples()
        .into_iter()
        .filter(move |sample| !required || sample["input"]["description"].is_string())
}

fn bash_row_samples() -> Vec<Value> {
    fixture_json("tool_views/bash-row-samples.json")
}

#[test]
fn bash_rows_keep_both_ends_and_prefer_the_description() {
    for pin in tool_view_pins().filter(|pin| pin.starts_with("tp2:bash:")) {
        let manifest = view(pin).unwrap();
        let input_schema = &manifest.tool.as_ref().unwrap().input_schema;
        let schema = &manifest.record_schema;
        let reports = registry::check_view(&manifest.template, schema, input_schema).unwrap();
        assert_eq!(reports.len(), 2);
        for report in reports {
            assert!(
                report.passed(),
                "{pin}: {:?} {:?}",
                report.problems,
                report.diagnostics
            );
        }
        let samples: Vec<_> = bash_row_samples_for(input_schema).collect();
        assert!(!samples.is_empty(), "{pin}: no valid row samples");
        for sample in &samples {
            let heights = registry::row_heights(
                &manifest.template["row"],
                schema,
                input_schema,
                &sample["input"],
                None,
                None,
            )
            .unwrap_or_else(|error| panic!("{pin}: {sample}: {error}"));
            assert_eq!(
                heights
                    .iter()
                    .map(|height| height.width)
                    .collect::<Vec<_>>(),
                registry::SAMPLE_WIDTHS
            );
            assert!(heights.iter().all(|height| height.waiting == height.filled));
            let tree = evaluate(
                pin,
                &manifest.template["row"],
                schema,
                input_schema,
                sample,
                Profile::ToolRow,
            );
            let [TreeNode::Component { name, props, .. }] = tree.blocks.as_slice() else {
                panic!("{pin}: expected a tool header, got {:?}", tree.blocks);
            };
            assert_eq!(name.as_str(), "ToolHeader");
            let props = |key| {
                props.iter().find_map(|(name, value)| match value {
                    TreeValue::String(value) if name.as_str() == key => Some(value.as_str()),
                    _ => None,
                })
            };
            assert_eq!(props("title"), sample["title"].as_str(), "{pin}: {sample}");
            assert_eq!(props("truncate"), Some("middle"), "{pin}: {sample}");
        }
    }
}

fn notice_samples(pin: &str) -> Vec<Value> {
    let example = match pin {
        "nv1:aft:hint:1" => Some((
            "Use search for the next lookup.",
            "It can match related names, too.",
        )),
        "nv1:aft:warning:1" => Some((
            "Project settings were ignored.",
            "Review aft.jsonc before retrying.",
        )),
        _ => None,
    };
    if let Some((summary, detail)) = example {
        return vec![
            json!({"input":{"summary":summary,"text":format!("{summary}\n\n{detail}"),"output_cut":false}}),
            json!({"input":{"summary":summary,"text":format!("{summary}\n\n…"),"output_cut":true}}),
        ];
    }
    let wake: Value = fixture_json(
        "notice-records/phone-reader-notice-records-aft-v2/02-wake-records-with-notices.json",
    );
    let riding: Value =
        fixture_json("notice-records/phone-reader-notice-records-aft-v2/03-notices-riding.json");
    let mut samples: Vec<_> = wake["result"]["notices"]
        .as_object()
        .unwrap()
        .values()
        .chain([&riding["result"]["calls"]["ck_one"][0]["noticeRecord"]])
        .filter(|record| record["view"] == pin)
        .map(|record| json!({"input":record["data"]}))
        .collect();
    if pin == FINISHED_NOTICE {
        samples.extend(finished_notice_samples());
    }
    samples.extend(outcomes::notice_samples(pin));
    samples
}

#[test]
fn notice_message_views_render_the_summary_and_full_text() {
    for (pin, title) in [
        ("nv1:aft:hint:1", "Hint about tools"),
        ("nv1:aft:warning:1", "Warning about tools"),
    ] {
        let view = notices::view(pin).unwrap();
        let manifest = notice_manifest(&view);
        let schema = serde_json::from_value(manifest["record_schema"].clone()).unwrap();
        for sample in notice_samples(pin) {
            for (slot, profile, header, field) in [
                ("row", Profile::ToolRow, "ToolHeader", "summary"),
                ("page", Profile::ToolPage, "CardHeader", "text"),
            ] {
                let tree = evaluate(
                    pin,
                    &manifest["template"][slot],
                    &schema,
                    &view.notice.data_schema,
                    &sample,
                    profile,
                );
                assert_eq!(
                    tree.blocks
                        .iter()
                        .find_map(|node| outcomes::string_prop(node, header, "title")),
                    Some(title),
                    "{pin} {slot}: {tree:?}"
                );
                let expected = sample["input"][field].as_str().unwrap();
                let has_text = |text| {
                    tree.blocks
                        .iter()
                        .any(|node| outcomes::string_prop(node, "ToolText", "text") == Some(text))
                };
                assert!(has_text(expected), "{pin} {slot}: {tree:?}");
                if slot == "page" {
                    assert_eq!(
                        has_text("The rest of the notice isn’t shown."),
                        sample["input"]["output_cut"].as_bool().unwrap(),
                        "{pin} {slot}: {tree:?}"
                    );
                }
            }
        }
    }
}

fn finished_notice_samples() -> impl Iterator<Item = Value> {
    bash_row_samples().into_iter().map(|sample| {
        let mut input = sample["input"].as_object().unwrap().clone();
        input.extend([
            ("kind".into(), json!("finished")),
            ("status".into(), json!("completed")),
            ("task_id".into(), json!("bash-demo1")),
            ("output_preview".into(), json!("")),
            ("output_cut".into(), json!(false)),
        ]);
        json!({"input":input,"label":sample["title"]})
    })
}

#[test]
fn finished_notice_link_uses_bash_title_without_changing_destination() {
    let view = notices::view(FINISHED_NOTICE).unwrap();
    let manifest = notice_manifest(&view);
    let schema = serde_json::from_value(manifest["record_schema"].clone()).unwrap();
    for sample in finished_notice_samples() {
        let tree = evaluate(
            FINISHED_NOTICE,
            &manifest["template"]["page"],
            &schema,
            &view.notice.data_schema,
            &sample,
            Profile::ToolPage,
        );
        let Some(TreeNode::Markdown { children, .. }) = tree.blocks.last() else {
            panic!("expected an inline link at the bottom of the finished card: {tree:?}");
        };
        let [TreeNode::Component { name, props, .. }] = children.as_slice() else {
            panic!("expected the Shells link, got {children:?}");
        };
        assert_eq!(name.as_str(), "OpenItem");
        let prop = |key| {
            props.iter().find_map(|(name, value)| match value {
                TreeValue::String(value) if name.as_str() == key => Some(value.as_str()),
                _ => None,
            })
        };
        assert_eq!(prop("id"), Some("shell:bash-demo1"));
        assert_eq!(prop("label"), sample["label"].as_str(), "{sample}");
    }
}

// The CLI checks page source but only measures rows. Measure the evaluated
// page separately at the same two widths, with the sample's detail and output.
fn measure_page(
    file: &str,
    sample_index: usize,
    document: &Value,
    schema: &RecordSchema,
    input_schema: &Value,
    sample: &Value,
) {
    let tree = evaluate(
        file,
        document,
        schema,
        input_schema,
        sample,
        Profile::ToolPage,
    );
    let revision = MeasureRevision {
        instance_epoch: 0,
        revision: 0,
        state_hash: "",
        tree: &tree,
        first: None,
    };
    for width in registry::SAMPLE_WIDTHS {
        let layout = LayoutContext {
            width: units(i128::from(width)),
            content_size_category: "large".into(),
            network: Network::Unknown,
            placement: Placement::Page,
        };
        let measured =
            occipital_lang::measure(&revision, &layout, &FixedMetrics).unwrap_or_else(|error| {
                panic!("{file}: page sample {sample_index}: width {width}: {error:?}")
            });
        println!(
            "{file}: page sample {sample_index}: width {width}: passed ({:?})",
            measured.height
        );
    }
}

pub(in crate::subc) fn evaluate(
    file: &str,
    document: &Value,
    schema: &RecordSchema,
    input_schema: &Value,
    sample: &Value,
    profile: Profile,
) -> Tree {
    let template = Template::parse(&serde_json::to_vec(document).unwrap()).unwrap();
    let mut context = CheckContext::new(profile);
    context.catalog = CatalogVersion::Tool1_1;
    context.execution_dialect = template.execution_dialect;
    context.notice = schema.name == "aft/notice/1";
    let mut view = json!({
        "call":{"phase":sample["callPhase"].as_str().unwrap_or("answered"),
                "startedAtMs":null,"finishedAtMs":null,
                "isError":sample["isError"],"outputBytes":null,"unanswered":null},
        "record":sample["record"],"completion":sample["completion"],"start":sample["start"]
    });
    if profile == Profile::ToolPage {
        for field in ["detail", "output", "live", "reads"] {
            view[field] = sample[field].clone();
        }
        view["media"] = sample.get("media").cloned().unwrap_or_else(|| json!([]));
    }
    context.tool = Some(ToolInputs {
        input: HostProjection {
            value: sample["input"].clone(),
            schema: registry::input(input_schema),
        },
        view: HostProjection {
            value: view,
            schema: registry::view(schema, profile),
        },
        truncated: false,
        truncated_fields: Vec::new(),
    });
    let evaluated = occipital_lang::evaluate_template(
        template.source.as_bytes(),
        &context,
        &HostValues::default(),
    )
    .unwrap_or_else(|error| panic!("{file}: {sample}: {error:?}"));
    assert!(
        evaluated.abort.is_none(),
        "{file}: {sample}: {:?}",
        evaluated.abort
    );
    evaluated.tree.expect("evaluated template")
}

// Match the CLI's synthetic metrics (not app fonts or points).
struct FixedMetrics;

fn units(value: i128) -> Decimal {
    Decimal::from_integer(value).unwrap()
}

impl Metrics for FixedMetrics {
    fn l(&self, _: TextStyle) -> Decimal {
        units(20)
    }

    fn t(&self, text: &str, _: TextStyle, width: Decimal, max_lines: Option<u32>) -> Decimal {
        let per_line = (width.to_string().parse::<f64>().unwrap() / 8.0)
            .floor()
            .max(1.0);
        let lines = (text.chars().count().max(1) as f64 / per_line).ceil() as i128;
        units(lines.min(i128::from(max_lines.unwrap_or(u32::MAX))) * 20)
    }

    fn tw(&self, text: &str, _: TextStyle) -> Decimal {
        units(text.chars().count() as i128 * 8)
    }
}
