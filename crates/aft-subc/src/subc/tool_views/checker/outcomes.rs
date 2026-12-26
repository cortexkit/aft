use super::*;

const WATCH_NOTICE: &str = "nv1:aft:bash_watch:1";
const LAST_LINE: &str = "last line";

const OUTCOMES: [Outcome; 3] = [
    Outcome {
        status: "killed",
        end: "killed",
        exit: Some(143),
        bash_text: "Stopped",
        notice_text: "Stopped",
        tone: "muted",
    },
    Outcome {
        status: "timed_out",
        end: "timed_out",
        exit: None,
        bash_text: "Timed out",
        notice_text: "Timed out",
        tone: "danger",
    },
    Outcome {
        status: "completed",
        end: "exited",
        exit: Some(1),
        bash_text: "Exit 1",
        notice_text: "Failed · exit 1",
        tone: "danger",
    },
];

#[derive(Clone, Copy)]
struct Outcome {
    status: &'static str,
    end: &'static str,
    exit: Option<i64>,
    bash_text: &'static str,
    notice_text: &'static str,
    tone: &'static str,
}

impl Outcome {
    fn bash_sample(self, background: bool, tail: bool) -> Value {
        let input = json!({"command":"printf 'last line'","description":"Print the last line"});
        let mut terminal = json!({"durationMs":8,"outcome":"error","phase":"foreground_finished","execution":"local","endReason":self.end});
        if let Some(code) = self.exit {
            terminal["exitCode"] = json!(code);
        }
        if background {
            terminal["phase"] = json!("background_finished");
            if tail {
                terminal["tail"] = json!([{"text":LAST_LINE,"tone":"danger"}]);
            }
            let started = json!({"durationMs":1,"outcome":"success","phase":"background_started","execution":"local","taskId":"bash-demo1"});
            json!({"input":input,"record":started,"completion":terminal})
        } else {
            json!({"input":input,"record":terminal,"output":LAST_LINE})
        }
    }

    fn notice_sample(self, kind: &str) -> Value {
        let mut input = json!({"kind":kind,"task_id":"bash-demo1","status":self.status,"command":"printf 'last line'","output_preview":LAST_LINE,"output_cut":false});
        if let Some(code) = self.exit {
            input["exit_code"] = json!(code);
        }
        if kind == "watch" {
            input["watch_reason"] = json!("task_exit");
        }
        json!({"input":input})
    }
}

pub(super) fn bash_samples(has_tail: bool) -> impl Iterator<Item = Value> {
    OUTCOMES.into_iter().flat_map(move |outcome| {
        [false, true]
            .into_iter()
            .map(move |background| outcome.bash_sample(background, has_tail))
    })
}

pub(super) fn notice_samples(pin: &str) -> impl Iterator<Item = Value> {
    let kind = match pin {
        FINISHED_NOTICE => Some("finished"),
        WATCH_NOTICE => Some("watch"),
        _ => None,
    };
    kind.into_iter().flat_map(|kind| {
        OUTCOMES
            .into_iter()
            .map(move |outcome| outcome.notice_sample(kind))
    })
}

#[test]
fn bash_tool_views_paint_stops_neutral_but_keep_errors_red() {
    let mut checked = 0;
    for pin in SHIPPED.keys().chain(VERSIONED_VIEW_PINS.iter()) {
        let view = view(pin).unwrap();
        let tool = view.tool.as_ref().unwrap();
        if tool.name != "bash" {
            continue;
        }
        let has_tail = view.record_schema.completion_fields.contains_key("tail");
        for outcome in OUTCOMES {
            for background in [false, true] {
                let (row, page) = render(
                    pin,
                    &view.template,
                    &view.record_schema,
                    &tool.input_schema,
                    &outcome.bash_sample(background, has_tail),
                );
                assert_row_failure(&row, outcome.tone == "danger");
                assert_text_tone(&page.blocks, outcome.bash_text, outcome.tone);
                if has_tail && background {
                    assert_text_tone(shell_output(&page).1, LAST_LINE, "danger");
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 0, "no Bash view samples checked");
}

#[test]
fn earlier_bash_pages_keep_the_previous_output_as_the_live_shell_fallback() {
    let current_bash_pins = current_bash_view_pins();
    for (pin, entry) in SHIPPED
        .iter()
        .filter(|(_, entry)| entry.tool.name == "bash")
    {
        let mut history = entry.history.as_slice();
        if current_bash_pins.contains_key(pin) && offers_runon(&entry.tool.input_schema) {
            // The help of `runon` has its own revision too.
            history = history.split_last().unwrap().1;
        }
        let (_, history) = history.split_last().expect("shortened-output revision");
        let history = if current_bash_pins.contains_key(pin) {
            // Argument help has its own revision but leaves the page unchanged.
            history.split_last().unwrap().1
        } else {
            history
        };
        let [.., previous, _, _, current, _retained_output] = history else {
            panic!("expected a live shell output revision for {pin}");
        };
        let schema = &current.record_schema;
        let mut previous_page = previous.template["page"].clone();
        // Compare with the pre-live fallback without its old page line caps.
        let source = previous_page["source"].as_str().unwrap();
        previous_page["source"] = json!(source
            .replace(" maxLines={1}", "")
            .replace(" maxLines={40}", ""));
        let input = json!({"command":"printf ok", "description":"Print output"});
        for (fields, task) in [
            (json!({"callPhase":"running"}), None),
            (json!({"output":"ok\n"}), None),
            (json!({}), None),
            (
                json!({"record":{"phase":"background_started","taskId":"bash-record"}}),
                Some("bash-record"),
            ),
            (
                json!({"record":{"phase":"background_started","taskId":"bash-record"},
                       "completion":{"phase":"background_finished","taskId":"bash-completion",
                                     "tail":[{"text":LAST_LINE,"tone":"danger"}]}}),
                Some("bash-completion"),
            ),
        ] {
            let mut sample = fields;
            sample["input"] = input.clone();
            if !schema.completion_fields.contains_key("tail") && sample["completion"].is_object() {
                sample["completion"].as_object_mut().unwrap().remove("tail");
            }
            let page = |template: &Value| {
                evaluate(
                    pin,
                    template,
                    schema,
                    &entry.tool.input_schema,
                    &sample,
                    Profile::ToolPage,
                )
            };
            let rendered = page(&current.template["page"]);
            let (shell, fallback) = shell_output(&rendered);
            assert_eq!(
                string_prop(shell, "ShellOutput", "task"),
                task,
                "{pin}: {sample}"
            );
            let mut without_live_shell = rendered.blocks[..rendered.blocks.len() - 1].to_vec();
            without_live_shell.extend_from_slice(fallback);
            assert_eq!(
                without_live_shell,
                page(&previous_page).blocks,
                "{pin}: {sample}"
            );
        }
    }
}

#[test]
fn bash_page_uses_retained_output_when_shells_is_unavailable() {
    let pin = "tp1:bash:019128a28f9f2724d2c086f93a1c74222b294ad95fee8b255fa799b257397a4f:3";
    let manifest = view(pin).unwrap();
    for (exit, detail, output, tail, expected) in [
        (
            0,
            json!({"stdout":"synthetic background success\n","stderr":""}),
            None,
            true,
            Some("synthetic background success\n"),
        ),
        (
            23,
            json!({"stdout":"synthetic background failure\n","stderr":""}),
            None,
            true,
            Some("synthetic background failure\n"),
        ),
        (
            23,
            json!({"stdout":"before error","stderr":"error\n"}),
            None,
            true,
            Some("before error\nerror\n"),
        ),
        (
            23,
            json!({"stdout":"","stderr":"error\n"}),
            Some(""),
            false,
            Some("error\n"),
        ),
        (
            0,
            json!({"stdout":"detail\n","stderr":""}),
            Some("canonical\n"),
            true,
            Some("canonical\n"),
        ),
        (0, Value::Null, None, true, None),
        (0, json!({"stdout":"","stderr":""}), None, false, None),
    ] {
        let mut sample = json!({
            "input":{"command":"printf done"},
            "record":{"durationMs":1,"outcome":"success","phase":"background_started","execution":"local","taskId":"bash-demo1"},
            "completion":{"durationMs":8,"outcome":if exit == 0 {"success"} else {"error"},"phase":"background_finished","execution":"local","endReason":"exited","exitCode":exit,"taskId":"bash-demo1"},
            "detail":detail, "output":output,
        });
        if tail {
            sample["completion"]["tail"] = json!([{"text":LAST_LINE,"tone":"neutral"}]);
        }
        let page = evaluate(
            pin,
            &manifest.template["page"],
            &manifest.record_schema,
            &manifest.tool.as_ref().unwrap().input_schema,
            &sample,
            Profile::ToolPage,
        );
        let (_, fallback) = shell_output(&page);
        assert_eq!(
            fallback
                .iter()
                .find_map(|node| string_prop(node, "CodeBlock", "codeString")),
            expected,
            "{sample}"
        );
        assert_eq!(
            fallback
                .iter()
                .any(|node| string_prop(node, "ToolText", "text") == Some("No output was kept.")),
            expected.is_none() && !tail,
            "{sample}"
        );
        if tail {
            assert_text_tone(fallback, LAST_LINE, "neutral");
        }
    }
}

#[test]
fn patch_row_keeps_the_file_label_and_status_in_fixed_space() {
    let (pin, entry) = SHIPPED
        .iter()
        .find(|(_, entry)| entry.tool.name == "patch")
        .unwrap();
    let manifest = view(pin).unwrap();
    let samples = tool_samples("patch", &entry.tool.input_schema, &manifest.record_schema);
    let row = evaluate(
        pin,
        &manifest.template["row"],
        &manifest.record_schema,
        &entry.tool.input_schema,
        &samples[0],
        Profile::ToolRow,
    );
    let [TreeNode::Component { name, children, .. }] = row.blocks.as_slice() else {
        panic!("expected one top-level Slot: {row:?}");
    };
    assert_eq!(name.as_str(), "Slot");
    let [header @ TreeNode::Component { children, .. }] = children.as_slice() else {
        panic!("expected one header in the Slot: {row:?}");
    };
    assert_eq!(string_prop(header, "ToolHeader", "title"), Some("a.rs"));
    assert_eq!(string_prop(header, "ToolHeader", "subtitle"), Some("src"));
    let [status] = children.as_slice() else {
        panic!("expected a trailing status Slot: {row:?}");
    };
    assert_eq!(string_prop(status, "Slot", "width"), Some("short"));
}

#[test]
fn patch_page_removes_only_the_diff_line_prefix() {
    let (pin, entry) = SHIPPED
        .iter()
        .find(|(_, entry)| entry.tool.name == "patch")
        .unwrap();
    let manifest = view(pin).unwrap();
    let page = evaluate(
        pin,
        &manifest.template["page"],
        &manifest.record_schema,
        &entry.tool.input_schema,
        &json!({"input":{"patchText":"*** Begin Patch\n*** End Patch"},
            "detail":{"files":[{"path":"a.txt","diff":"--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n   keep spaces\n--old-value\n++new+value\n"}]}}),
        Profile::ToolPage,
    );
    let Some(TreeValue::List(hunks)) = page
        .blocks
        .iter()
        .find_map(|node| prop(node, "Diff", "hunks"))
    else {
        panic!("expected a diff: {page:?}");
    };
    let [TreeValue::Record(hunk)] = hunks.as_slice() else {
        panic!("expected one hunk: {hunks:?}");
    };
    let Some((_, TreeValue::List(lines))) = hunk.iter().find(|(key, _)| key.as_str() == "lines")
    else {
        panic!("expected hunk lines: {hunk:?}");
    };
    assert_eq!(lines.len(), 3);
    for (line, (expected_kind, expected_text)) in lines.iter().zip([
        ("context", "  keep spaces"),
        ("delete", "-old-value"),
        ("add", "+new+value"),
    ]) {
        let TreeValue::Record(fields) = line else {
            panic!("expected a diff line: {line:?}");
        };
        for (field, expected) in [("kind", expected_kind), ("text", expected_text)] {
            assert!(
                fields.iter().any(|(key, value)| {
                    key.as_str() == field
                        && matches!(value, TreeValue::String(text) if text.as_str() == expected)
                }),
                "expected {field}={expected:?} in {fields:?}"
            );
        }
    }
}

#[test]
fn bash_page_says_when_retained_output_was_shortened() {
    const NOTICE: &str = "Output was shortened to fit; the end may be missing.";
    let mut checked = 0;
    for pin in SHIPPED.keys().chain(VERSIONED_VIEW_PINS.iter()) {
        let manifest = view(pin).unwrap();
        let tool = manifest.tool.as_ref().unwrap();
        if tool.name != "bash" {
            continue;
        }
        for (detail, output, shown) in [
            // The detail lost its end and nothing else holds the output.
            (
                json!({"stdout":"first part","stderr":"","truncated":true}),
                None,
                true,
            ),
            (
                json!({"stdout":"","stderr":"first part","truncated":true}),
                Some(""),
                true,
            ),
            // Whole output, or the reply's own output text.
            (json!({"stdout":"whole\n","stderr":""}), None, false),
            (
                json!({"stdout":"first part","stderr":"","truncated":true}),
                Some("reply\n"),
                false,
            ),
            // Nothing kept: the page already says so.
            (
                json!({"stdout":"","stderr":"","truncated":true}),
                None,
                false,
            ),
        ] {
            let sample = json!({
                "input":{"command":"printf done","description":"Print done"},
                "record":{"durationMs":8,"outcome":"error","phase":"foreground_finished","execution":"local","endReason":"exited","exitCode":1},
                "detail":detail, "output":output,
            });
            let page = evaluate(
                pin,
                &manifest.template["page"],
                &manifest.record_schema,
                &tool.input_schema,
                &sample,
                Profile::ToolPage,
            );
            let (_, fallback) = shell_output(&page);
            let notice = fallback
                .iter()
                .find(|node| string_prop(node, "ToolText", "text") == Some(NOTICE));
            assert_eq!(notice.is_some(), shown, "{pin}: {sample}");
            if let Some(notice) = notice {
                assert_eq!(string_prop(notice, "ToolText", "tone"), Some("warning"));
                // The warning sits between the output heading and the output.
                let position =
                    |wanted: &TreeNode| fallback.iter().position(|node| std::ptr::eq(node, wanted));
                let code = fallback
                    .iter()
                    .find(|node| string_prop(node, "CodeBlock", "codeString").is_some())
                    .unwrap();
                assert_eq!(position(notice).unwrap() + 1, position(code).unwrap());
            }
            checked += 1;
        }
    }
    assert!(checked > 0, "no Bash views checked");
}

#[test]
fn hashline_edit_page_draws_each_files_hunks_under_its_name() {
    let hashline = versions::current_pin_tools()
        .find(|tool| tool.name == "edit" && tool.input_schema["properties"].get("patch").is_some())
        .unwrap();
    let pin = hashline.schema_pin().encode().unwrap();
    let manifest = view(&pin).unwrap();
    let hunk = |title: &str| json!({"title":title,"oldStart":1,"newStart":1,"lines":[{"kind":"delete","text":"old"},{"kind":"add","text":"new"}]});
    let render = |files: Value, hunks: Value| {
        let sample = json!({
            "input":{"patch":"[src/a.rs#ABCD]\nPUT 1:\n+new"},
            "record":{"durationMs":1,"outcome":"success"},
            "completion":{"durationMs":12,"outcome":"success","fileCount":2,"modifiedCount":2,"createdCount":0,"deletedCount":0,"movedCount":0,"addedLines":3,"removedLines":3},
            "detail":{"schema":"aft/files-detail/1","revision":1,"files":files,"hunks":hunks},
        });
        let page = evaluate(
            &pin,
            &manifest.template["page"],
            &manifest.record_schema,
            &hashline.input_schema,
            &sample,
            Profile::ToolPage,
        );
        let diffs: Vec<_> = page
            .blocks
            .iter()
            .filter_map(|node| match prop(node, "Diff", "hunks")? {
                TreeValue::List(hunks) => Some((
                    string_prop(node, "Diff", "path").map(str::to_owned),
                    hunks.len(),
                )),
                other => panic!("expected a hunk list: {other:?}"),
            })
            .collect();
        let names: Vec<_> = page
            .blocks
            .iter()
            .filter_map(|node| string_prop(node, "ToolText", "text"))
            .filter(|text| text.starts_with("src/"))
            .map(str::to_owned)
            .collect();
        (diffs, names)
    };
    let three = json!([
        hunk("Change 1 · line 1"),
        hunk("Change 2 · line 1"),
        hunk("Change 3 · line 9")
    ]);
    let named = |path: &str| Some(path.to_owned());

    // Each file's run of hunks is drawn in its own diff, headed by its name.
    let (diffs, names) = render(
        json!([
            {"change":"modified","path":"src/a.rs","firstHunk":0,"hunkCount":1},
            {"change":"modified","path":"src/b.rs","firstHunk":1,"hunkCount":2}
        ]),
        three.clone(),
    );
    assert_eq!(diffs, [(named("src/a.rs"), 1), (named("src/b.rs"), 2)]);
    assert!(names.is_empty(), "{names:?}");

    // A cut that removed a file's hunks still names that file.
    let (diffs, names) = render(
        json!([
            {"change":"modified","path":"src/a.rs","firstHunk":0,"hunkCount":1},
            {"change":"modified","path":"src/b.rs","firstHunk":1,"hunkCount":2}
        ]),
        json!([hunk("Change 1 · line 1")]),
    );
    assert_eq!(diffs, [(named("src/a.rs"), 1)]);
    assert_eq!(names, ["src/b.rs"]);

    // A record written before files named their hunks keeps one combined diff.
    let (diffs, names) = render(
        json!([
            {"change":"modified","path":"src/a.rs"},
            {"change":"modified","path":"src/b.rs"}
        ]),
        three,
    );
    assert_eq!(diffs, [(None, 3)]);
    assert_eq!(names, ["src/a.rs", "src/b.rs"]);
}

fn shell_output(page: &Tree) -> (&TreeNode, &[TreeNode]) {
    let Some(node @ TreeNode::Component { name, children, .. }) = page.blocks.last() else {
        panic!("expected shell output at the bottom of the bash page: {page:?}");
    };
    assert_eq!(name.as_str(), "ShellOutput", "{page:?}");
    (node, children)
}

#[test]
fn bash_terminal_notices_paint_stops_neutral_but_keep_errors_red() {
    for (pin, kind) in [(FINISHED_NOTICE, "finished"), (WATCH_NOTICE, "watch")] {
        let view = notices::view(pin).unwrap();
        let manifest = notice_manifest(&view);
        let schema = serde_json::from_value(manifest["record_schema"].clone()).unwrap();
        let render_sample = |sample: &Value| {
            render(
                pin,
                &manifest["template"],
                &schema,
                &view.notice.data_schema,
                sample,
            )
        };
        for outcome in OUTCOMES {
            let (row, page) = render_sample(&outcome.notice_sample(kind));
            assert_row_failure(&row, outcome.tone == "danger");
            assert_text_tone(&page.blocks, outcome.notice_text, outcome.tone);
            if kind == "watch" {
                assert_watch_link(&page);
            }
        }
        if kind == "watch" {
            let mut sample = OUTCOMES[0].notice_sample(kind);
            sample["input"]["watch_reason"] = json!("pattern_match");
            sample["input"]["watch_match"] = json!("ready");
            let (row, page) = render_sample(&sample);
            assert_row_failure(&row, false);
            assert_text_tone(&page.blocks, "Printed “ready”", "muted");
            assert_watch_link(&page);
        }
    }
}

fn assert_edit_page_says_the_diff_is_unavailable(record: Value) {
    let mut checked = 0;
    for pin in SHIPPED.keys().chain(VERSIONED_VIEW_PINS.iter()) {
        let view = view(pin).unwrap();
        let tool = view.tool.as_ref().unwrap();
        // The Hashline edit takes a patch, and its page has no such line.
        if tool.name != "edit" || tool.input_schema["properties"].get("patch").is_some() {
            continue;
        }
        let sample = json!({
            "input":{"path":"a.txt","edits":[{"oldString":"old","newString":"new"}]},
            "record":record
        });
        let page = evaluate(
            pin,
            &view.template["page"],
            &view.record_schema,
            &tool.input_schema,
            &sample,
            Profile::ToolPage,
        );
        assert!(page.blocks.iter().any(|node| {
            string_prop(node, "CardHeader", "subtitle")
                .is_some_and(|text| text.starts_with("Applied"))
        }));
        // A missing diff doesn't prove that one was kept earlier, so this is
        // the only line the page may show about it.
        let texts: Vec<_> = page
            .blocks
            .iter()
            .filter_map(|node| string_prop(node, "ToolText", "text"))
            .collect();
        assert_eq!(
            texts,
            ["The full diff isn’t available. This shows the changes the Fonso asked for."],
            "{pin}"
        );
        assert_text_tone(&page.blocks, texts[0], "warning");
        assert!(
            page.blocks.iter().any(|node| {
                string_prop(node, "CodeBlock", "codeString") == Some("old\n→\nnew")
            }),
            "{pin}: {page:?}"
        );
        checked += 1;
    }
    assert!(checked > 0, "no edit views checked");
}

#[test]
fn edit_page_says_the_diff_is_unavailable_for_a_changed_edit() {
    assert_edit_page_says_the_diff_is_unavailable(json!({
        "outcome":"success","durationMs":8,"fileCount":1,"modifiedCount":1,
        "createdCount":0,"movedCount":0,"deletedCount":0,
        "location":"outside_project","addedLines":1,"removedLines":2
    }));
}

#[test]
fn edit_page_says_the_diff_is_unavailable_without_net_changes() {
    assert_edit_page_says_the_diff_is_unavailable(json!({
        "outcome":"success","durationMs":8,"fileCount":0,"modifiedCount":0,
        "createdCount":0,"movedCount":0,"deletedCount":0
    }));
}

fn render(
    pin: &str,
    template: &Value,
    schema: &RecordSchema,
    input_schema: &Value,
    sample: &Value,
) -> (Tree, Tree) {
    let render =
        |slot: &str, profile| evaluate(pin, &template[slot], schema, input_schema, sample, profile);
    (
        render("row", Profile::ToolRow),
        render("page", Profile::ToolPage),
    )
}

fn assert_row_failure(row: &Tree, expected: bool) {
    let actual = row
        .blocks
        .iter()
        .find_map(|node| prop(node, "ToolHeader", "failed"));
    assert_eq!(actual, Some(&TreeValue::Boolean(expected)), "{row:?}");
}

fn assert_text_tone(blocks: &[TreeNode], text: &str, tone: &str) {
    let actual = blocks.iter().find_map(|node| {
        (string_prop(node, "ToolText", "text") == Some(text))
            .then(|| string_prop(node, "ToolText", "tone"))
            .flatten()
    });
    assert_eq!(actual, Some(tone), "{text}: {blocks:?}");
}

fn assert_watch_link(page: &Tree) {
    let Some(TreeNode::Markdown { children, .. }) = page.blocks.last() else {
        panic!("expected the watch notice's Shells link: {page:?}");
    };
    let [link] = children.as_slice() else {
        panic!("expected one inline link, got {children:?}");
    };
    assert_eq!(
        string_prop(link, "OpenItem", "id"),
        Some("shell:bash-demo1")
    );
    assert_eq!(
        string_prop(link, "OpenItem", "label"),
        Some("Shell bash-demo1")
    );
}

fn string_prop<'a>(node: &'a TreeNode, component: &str, key: &str) -> Option<&'a str> {
    match prop(node, component, key)? {
        TreeValue::String(value) => Some(value.as_str()),
        _ => None,
    }
}

fn prop<'a>(node: &'a TreeNode, component: &str, key: &str) -> Option<&'a TreeValue> {
    let TreeNode::Component { name, props, .. } = node else {
        return None;
    };
    if name.as_str() != component {
        return None;
    }
    props
        .iter()
        .find(|(name, _)| name.as_str() == key)
        .map(|(_, value)| value)
}
