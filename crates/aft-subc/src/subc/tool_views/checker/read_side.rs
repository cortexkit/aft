//! Samples for the read-side views: hand-made cases for states a native call
//! can't easily reach (counts AFT stopped short of, a running call), plus every
//! case in the recorded sample set. Each hand-made case names the row it
//! expects, so the words are checked, not just evaluated.
use super::*;

pub(super) const SAMPLE_SET: &str = "tool_views/aft-provider-views-read-side-v1";

fn ok(record: Value) -> Value {
    let mut record = record;
    record["outcome"] = json!("success");
    record["durationMs"] = json!(4);
    record
}

fn error(reason: &str) -> Value {
    json!({"outcome":"error","durationMs":4,"reason":reason})
}

fn case(
    input: Value,
    record: Value,
    title: &str,
    second: Option<&str>,
    ended: Option<&str>,
) -> Value {
    json!({"input":input,"record":record,"title":title,"second":second,"ended":ended,
        "output":"reply text as written"})
}

fn running(input: Value, title: &str, second: Option<&str>) -> Value {
    json!({"input":input,"callPhase":"running","title":title,"second":second,"ended":null})
}

/// Hand-made cases with the row each one must draw.
pub(super) fn expected_rows(name: &str) -> Vec<Value> {
    let path = "crates/aft/src/display.rs";
    match name {
        "read" => {
            let input = json!({"path":path});
            let text = |extra: Value| {
                let mut record = json!({"path":path,"readKind":"text"});
                record
                    .as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                ok(record)
            };
            let issue = json!({"path":"issue://cortexkit/aft/1919"});
            vec![
                case(
                    input.clone(),
                    text(json!({"shownStart":1,"shownEnd":1618,"totalLines":1618})),
                    "display.rs",
                    Some("aft/src"),
                    Some("1,618 lines"),
                ),
                case(
                    input.clone(),
                    text(
                        json!({"askedStart":120,"askedEnd":245,"shownStart":120,"shownEnd":245,"totalLines":1618}),
                    ),
                    "display.rs",
                    Some("aft/src"),
                    Some("lines 120–245"),
                ),
                case(
                    input.clone(),
                    text(
                        json!({"askedStart":5,"askedEnd":5,"shownStart":5,"shownEnd":5,"totalLines":1618}),
                    ),
                    "display.rs",
                    Some("aft/src"),
                    Some("line 5"),
                ),
                case(
                    input.clone(),
                    text(json!({"shownStart":1,"shownEnd":1,"totalLines":1})),
                    "display.rs",
                    Some("aft/src"),
                    Some("1 line"),
                ),
                case(
                    json!({"path":"docs/shot.png"}),
                    ok(
                        json!({"path":"docs/shot.png","readKind":"picture","widthPx":1280,"heightPx":800,"imageFormat":"png"}),
                    ),
                    "shot.png",
                    Some("docs"),
                    Some("1280×800"),
                ),
                case(
                    json!({"path":"crates/aft/src"}),
                    ok(
                        json!({"path":"crates/aft/src","readKind":"folder","shownEntries":24,"totalEntries":24}),
                    ),
                    "src",
                    Some("crates/aft"),
                    Some("24 entries"),
                ),
                case(
                    json!({"path":"crates/aft/src"}),
                    ok(
                        json!({"path":"crates/aft/src","readKind":"folder","shownEntries":200,"totalEntriesLowerBound":200}),
                    ),
                    "src",
                    Some("crates/aft"),
                    Some("200+ entries"),
                ),
                case(
                    issue.clone(),
                    ok(
                        json!({"readKind":"github_issue","repository":"cortexkit/aft","number":1919,"commentCount":12}),
                    ),
                    "Issue #1919",
                    Some("cortexkit/aft"),
                    Some("12 comments"),
                ),
                case(
                    json!({"path":"pr://cortexkit/aft/1966"}),
                    ok(
                        json!({"readKind":"github_pull_request","repository":"cortexkit/aft","number":1966,"commentCount":1}),
                    ),
                    "Pull request #1966",
                    Some("cortexkit/aft"),
                    Some("1 comment"),
                ),
                case(
                    input.clone(),
                    json!({"outcome":"error","durationMs":4,"reason":"file_not_found","path":path}),
                    "display.rs",
                    Some("aft/src"),
                    Some("Not found"),
                ),
                case(
                    input.clone(),
                    error("consent"),
                    "display.rs",
                    Some("aft/src"),
                    Some("Not allowed"),
                ),
                case(
                    input.clone(),
                    error("failed"),
                    "display.rs",
                    Some("aft/src"),
                    Some("Failed"),
                ),
                running(input, "display.rs", Some("aft/src")),
            ]
        }
        "grep" => {
            let input = json!({"pattern":"fn handle_","path":"crates/aft"});
            vec![
                case(
                    input.clone(),
                    ok(
                        json!({"pattern":"fn handle_","folder":"crates/aft","shownFiles":5,"shownHits":22,"totalFiles":5,"totalHits":22,"coverage":"complete"}),
                    ),
                    "fn handle_",
                    Some("crates/aft"),
                    Some("22 matches in 5 files"),
                ),
                case(
                    input.clone(),
                    ok(
                        json!({"pattern":"fn handle_","folder":"crates/aft","shownFiles":1,"shownHits":1,"totalFiles":1,"totalHits":1,"coverage":"complete"}),
                    ),
                    "fn handle_",
                    Some("crates/aft"),
                    Some("1 match in 1 file"),
                ),
                case(
                    input.clone(),
                    ok(
                        json!({"pattern":"fn handle_","folder":"crates/aft","shownFiles":40,"shownHits":100,"totalFilesLowerBound":40,"totalHitsLowerBound":500,"coverage":"incomplete"}),
                    ),
                    "fn handle_",
                    Some("crates/aft"),
                    Some("500+ matches in 40+ files"),
                ),
                case(
                    json!({"pattern":"needle"}),
                    ok(
                        json!({"pattern":"needle","folder":".","shownFiles":0,"shownHits":0,"totalFiles":0,"totalHits":0,"coverage":"complete"}),
                    ),
                    "needle",
                    None,
                    Some("No matches"),
                ),
                // A search AFT stopped short of has found nothing yet; that is
                // not proof nothing matches.
                case(
                    json!({"pattern":"needle"}),
                    ok(
                        json!({"pattern":"needle","folder":".","shownFiles":0,"shownHits":0,"totalFilesLowerBound":0,"totalHitsLowerBound":0,"coverage":"incomplete"}),
                    ),
                    "needle",
                    None,
                    Some("0+ matches in 0+ files"),
                ),
                case(
                    input.clone(),
                    error("invalid_pattern"),
                    "fn handle_",
                    Some("crates/aft"),
                    Some("Failed"),
                ),
                running(input, "fn handle_", Some("crates/aft")),
            ]
        }
        "search" => {
            let input = json!({"query":"how are retries bounded"});
            vec![
                case(
                    input.clone(),
                    ok(
                        json!({"query":"how are retries bounded","shownResults":8,"shownFiles":3,"totalResults":8,"totalFiles":3,"coverage":"complete"}),
                    ),
                    "how are retries bounded",
                    None,
                    Some("8 results"),
                ),
                case(
                    input.clone(),
                    ok(
                        json!({"query":"how are retries bounded","shownResults":1,"shownFiles":1,"totalResults":1,"totalFiles":1,"coverage":"complete"}),
                    ),
                    "how are retries bounded",
                    None,
                    Some("1 result"),
                ),
                case(
                    json!({"pattern":"retry_limit","path":"crates"}),
                    ok(
                        json!({"folder":"crates","shownResults":10,"shownFiles":4,"totalResultsLowerBound":1000,"totalFilesLowerBound":40,"coverage":"incomplete"}),
                    ),
                    "retry_limit",
                    Some("crates"),
                    Some("1,000+ results"),
                ),
                case(
                    input.clone(),
                    ok(
                        json!({"query":"how are retries bounded","shownResults":0,"shownFiles":0,"totalResults":0,"totalFiles":0,"coverage":"complete"}),
                    ),
                    "how are retries bounded",
                    None,
                    Some("No results"),
                ),
                case(
                    json!({"query":"never_present_needle","path":"src"}),
                    ok(
                        json!({"query":"never_present_needle","folder":"src","shownResults":0,"shownFiles":0,"totalResultsLowerBound":0,"totalFilesLowerBound":0,"coverage":"incomplete"}),
                    ),
                    "never_present_needle",
                    Some("src"),
                    Some("0+ results"),
                ),
                running(input, "how are retries bounded", None),
            ]
        }
        "glob" => {
            let input = json!({"pattern":"**/*.rs"});
            vec![
                case(
                    input.clone(),
                    ok(
                        json!({"pattern":"**/*.rs","folder":".","shownNames":124,"totalNames":124,"coverage":"complete"}),
                    ),
                    "**/*.rs",
                    None,
                    Some("124 files"),
                ),
                case(
                    input.clone(),
                    ok(
                        json!({"pattern":"**/*.rs","folder":".","shownNames":1,"totalNames":1,"coverage":"complete"}),
                    ),
                    "**/*.rs",
                    None,
                    Some("1 file"),
                ),
                case(
                    json!({"pattern":"**/*.rs","path":"crates"}),
                    ok(
                        json!({"pattern":"**/*.rs","folder":"crates","shownNames":100,"totalNamesLowerBound":1000,"coverage":"incomplete"}),
                    ),
                    "**/*.rs",
                    Some("crates"),
                    Some("1,000+ files"),
                ),
                case(
                    input.clone(),
                    ok(
                        json!({"pattern":"**/*.rs","folder":".","shownNames":0,"totalNames":0,"coverage":"complete"}),
                    ),
                    "**/*.rs",
                    None,
                    Some("No files"),
                ),
                case(
                    input.clone(),
                    ok(
                        json!({"pattern":"**/*.rs","folder":".","shownNames":0,"totalNamesLowerBound":0,"coverage":"incomplete"}),
                    ),
                    "**/*.rs",
                    None,
                    Some("0+ files"),
                ),
                running(input, "**/*.rs", None),
            ]
        }
        "outline" => vec![
            case(
                json!({"target":path}),
                ok(
                    json!({"path":path,"targetCount":1,"symbolCount":42,"fileCount":1,"coverage":"complete"}),
                ),
                "display.rs",
                Some("aft/src"),
                Some("42 symbols"),
            ),
            case(
                json!({"target":"crates/aft/src"}),
                ok(
                    json!({"path":"crates/aft/src","targetCount":1,"symbolCount":300,"fileCount":12,"folder":true,"coverage":"complete"}),
                ),
                "src",
                Some("crates/aft"),
                Some("12 files"),
            ),
            // A file listing counts files, even when it lists only one.
            case(
                json!({"target":"src","files":true}),
                ok(
                    json!({"path":"src","targetCount":1,"symbolCount":0,"fileCount":1,"coverage":"complete"}),
                ),
                "src",
                Some(""),
                Some("1 file"),
            ),
            case(
                json!({"target":"https://example.com/docs/guide.md"}),
                ok(json!({"targetCount":1,"symbolCount":1,"fileCount":1,"coverage":"complete"})),
                "https://example.com/docs/guide.md",
                None,
                Some("1 symbol"),
            ),
            case(
                json!({"target":["src/alpha.rs","src/beta.rs"]}),
                ok(json!({"targetCount":2,"symbolCount":7,"fileCount":2,"coverage":"complete"})),
                "alpha.rs",
                Some("src"),
                Some("2 files"),
            ),
            case(
                json!({"target":path}),
                error("file_not_found"),
                "display.rs",
                Some("aft/src"),
                Some("Not found"),
            ),
            running(json!({"target":path}), "display.rs", Some("aft/src")),
        ],
        "zoom" => {
            let input = json!({"batch":[{"target":path,"symbols":["publish","emit","retire"]}]});
            vec![
                case(
                    input.clone(),
                    ok(
                        json!({"path":path,"targetCount":1,"symbols":["publish","emit","retire"],"symbolCount":3,"coverage":"complete"}),
                    ),
                    "publish and 2 more",
                    Some("display.rs"),
                    Some("3 symbols"),
                ),
                case(
                    json!({"batch":[{"target":path,"symbols":"publish"}]}),
                    ok(
                        json!({"path":path,"targetCount":1,"symbols":["publish"],"symbolCount":1,"coverage":"complete"}),
                    ),
                    "publish",
                    Some("display.rs"),
                    Some("1 symbol"),
                ),
                case(
                    input.clone(),
                    error("file_not_found"),
                    "publish",
                    Some("display.rs"),
                    Some("Not found"),
                ),
                running(input, "publish", Some("display.rs")),
            ]
        }
        "bash_status" => {
            let input = json!({"taskId":"bash-1a2b3c4d"});
            let state = |state: &str, code: Option<i64>| {
                let mut record = json!({"taskId":"bash-1a2b3c4d","description":"Run the unit tests","state":state,"startedAtMs":1});
                if let Some(code) = code {
                    record["exitCode"] = json!(code);
                }
                ok(record)
            };
            vec![
                case(
                    input.clone(),
                    state("running", None),
                    "Run the unit tests",
                    None,
                    Some("Running"),
                ),
                case(
                    input.clone(),
                    state("completed", Some(0)),
                    "Run the unit tests",
                    None,
                    Some("Exit 0"),
                ),
                case(
                    input.clone(),
                    state("failed", Some(101)),
                    "Run the unit tests",
                    None,
                    Some("Exit 101"),
                ),
                case(
                    input.clone(),
                    state("killed", Some(137)),
                    "Run the unit tests",
                    None,
                    Some("Stopped"),
                ),
                case(
                    input.clone(),
                    ok(json!({"taskId":"bash-1a2b3c4d","state":"running","startedAtMs":1})),
                    "bash-1a2b3c4d",
                    None,
                    Some("Running"),
                ),
                case(
                    input.clone(),
                    error("task_not_found"),
                    "bash-1a2b3c4d",
                    None,
                    Some("Not found"),
                ),
                running(input, "bash-1a2b3c4d", None),
            ]
        }
        "bash_watch" => {
            let input = json!({"taskId":"bash-1a2b3c4d"});
            let watch = |state: &str, code: Option<i64>, end: &str| {
                let mut record = json!({"taskId":"bash-1a2b3c4d","description":"Run the unit tests","state":state,"startedAtMs":1,"watchEnd":end,"coverage":"complete"});
                if let Some(code) = code {
                    record["exitCode"] = json!(code);
                }
                ok(record)
            };
            vec![
                case(
                    input.clone(),
                    watch("completed", Some(0), "finished"),
                    "Run the unit tests",
                    None,
                    Some("Exit 0"),
                ),
                case(
                    input.clone(),
                    watch("running", None, "matched"),
                    "Run the unit tests",
                    None,
                    Some("Still running"),
                ),
                case(
                    input.clone(),
                    watch("running", None, "wait_timeout"),
                    "Run the unit tests",
                    None,
                    Some("Timed out"),
                ),
                case(
                    input.clone(),
                    error("task_not_found"),
                    "bash-1a2b3c4d",
                    None,
                    Some("Not found"),
                ),
            ]
        }
        "bash_kill" => {
            let input = json!({"taskId":"bash-1a2b3c4d"});
            let kill = |state: &str, result: Option<&str>| {
                let mut record = json!({"taskId":"bash-1a2b3c4d","description":"Run the unit tests","state":state,"startedAtMs":1});
                if let Some(result) = result {
                    record["killResult"] = json!(result);
                }
                ok(record)
            };
            vec![
                case(
                    input.clone(),
                    kill("killed", Some("stopped")),
                    "Run the unit tests",
                    None,
                    Some("Stopped"),
                ),
                case(
                    input.clone(),
                    kill("completed", Some("already_finished")),
                    "Run the unit tests",
                    None,
                    Some("Already finished"),
                ),
                case(
                    input.clone(),
                    kill("fate_unknown", Some("fate_unknown")),
                    "Run the unit tests",
                    None,
                    Some("Not stopped"),
                ),
                case(
                    input.clone(),
                    error("task_not_found"),
                    "bash-1a2b3c4d",
                    None,
                    Some("Not found"),
                ),
            ]
        }
        other => panic!("no read-side samples for {other}"),
    }
}

/// The recorded cases for one tool: each case's input, its display bodies
/// and the reply text the page shows.
pub(super) fn recorded(name: &str) -> Vec<Value> {
    let calls = crate::test_support::manifest_dir()
        .join("../aft/tests/fixtures")
        .join(SAMPLE_SET)
        .join("calls");
    let mut cases: Vec<_> = std::fs::read_dir(&calls)
        .unwrap_or_else(|error| panic!("read {}: {error}", calls.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    cases.sort();
    cases
        .into_iter()
        .filter_map(|case| {
            let meta: Value =
                serde_json::from_slice(&std::fs::read(case.join("case.json")).unwrap()).unwrap();
            (meta["tool"] == name).then(|| recorded_sample(&case, meta))
        })
        .collect()
}

fn recorded_sample(case: &std::path::Path, meta: Value) -> Value {
    let read = |file: &str| -> Value {
        serde_json::from_slice(&std::fs::read(case.join(file)).unwrap()).unwrap()
    };
    let mut sample = json!({
        "input": read("input.json"),
        "output": std::fs::read_to_string(case.join("reply.txt")).unwrap(),
        "isError": meta["isError"],
        "title": meta["title"], "second": meta["second"], "ended": meta["ended"],
    });
    let mut frames: Vec<_> = std::fs::read_dir(case)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with(|c: char| c.is_ascii_digit()))
        .collect();
    frames.sort();
    for frame in frames {
        let write = read(&frame);
        let kind = write["arguments"]["kind"].as_str().unwrap().to_owned();
        sample[kind] = write["arguments"]["body"].clone();
    }
    sample
}

pub(super) fn samples(name: &str) -> Vec<Value> {
    let mut samples = expected_rows(name);
    samples.extend(recorded(name));
    samples
}

fn string_prop<'a>(
    props: &'a [(occipital_lang::DisplayText, TreeValue)],
    key: &str,
) -> Option<&'a str> {
    props.iter().find_map(|(name, value)| match value {
        TreeValue::String(value) if name.as_str() == key => Some(value.as_str()),
        _ => None,
    })
}

pub(in crate::subc) fn assert_picture_page(tree: &Tree, media: &[&str], output: &str) {
    let values = |component: &str, property: &str| {
        tree.blocks
            .iter()
            .filter_map(|node| match node {
                TreeNode::Component { name, props, .. } if name.as_str() == component => {
                    Some(string_prop(props, property))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        values("Picture", "media"),
        media.iter().copied().map(Some).collect::<Vec<_>>(),
        "{tree:?}"
    );
    assert_eq!(
        values("CodeBlock", "codeString"),
        if media.is_empty() {
            vec![Some(output)]
        } else {
            vec![]
        },
        "{tree:?}"
    );
}

/// The row's tool header, inside the row's one Slot.
pub(in crate::subc) fn row_header(tree: &Tree) -> &TreeNode {
    let [TreeNode::Component { name, children, .. }] = tree.blocks.as_slice() else {
        panic!("expected one slot, got {:?}", tree.blocks);
    };
    assert_eq!(name.as_str(), "Slot");
    let [header] = children.as_slice() else {
        panic!("expected one tool header, got {children:?}");
    };
    header
}

/// The title, second part and right end a row drew.
fn row_words(tree: &Tree) -> (Option<String>, Option<String>, Option<String>) {
    let TreeNode::Component {
        name,
        props,
        children,
        ..
    } = row_header(tree)
    else {
        panic!("expected one tool header, got {:?}", tree.blocks);
    };
    assert_eq!(name.as_str(), "ToolHeader");
    let ended = children.iter().find_map(|slot| match slot {
        TreeNode::Component { children, .. } => children.iter().find_map(|text| match text {
            TreeNode::Component { name, props, .. } if name.as_str() == "ToolText" => {
                string_prop(props, "text").map(str::to_owned)
            }
            _ => None,
        }),
        _ => None,
    });
    (
        string_prop(props, "title").map(str::to_owned),
        string_prop(props, "subtitle").map(str::to_owned),
        ended,
    )
}

#[test]
fn read_side_templates_pass_the_catalog_checker() {
    // Collect every pin's problems so one run shows them all.
    let mut problems = Vec::new();
    for pin in super::super::served::VIEWS.read_side.keys() {
        let manifest = view(pin).unwrap();
        let tool = manifest.tool.as_ref().unwrap();
        if tool.name == "read" {
            assert_eq!(
                manifest.template["page"]["catalog"]["digest"],
                super::super::current::CATALOG_DIGEST
            );
        }
        let reports = registry::check_view(
            &manifest.template,
            &manifest.record_schema,
            &tool.input_schema,
        )
        .unwrap();
        assert_eq!(reports.len(), 2, "{pin}");
        for report in reports.into_iter().filter(|report| !report.passed()) {
            problems.push(format!("{pin}: {report:?}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn read_side_rows_say_the_approved_words() {
    let mut checked = 0;
    for pin in super::super::served::VIEWS.read_side.keys() {
        let manifest = view(pin).unwrap();
        let tool = manifest.tool.as_ref().unwrap();
        for sample in samples(&tool.name) {
            let tree = evaluate(
                pin,
                &manifest.template["row"],
                &manifest.record_schema,
                &tool.input_schema,
                &sample,
                Profile::ToolRow,
            );
            let (title, second, ended) = row_words(&tree);
            assert_eq!(
                title.as_deref(),
                sample["title"].as_str(),
                "{pin}: {sample}"
            );
            assert_eq!(
                second.as_deref(),
                sample["second"].as_str(),
                "{pin}: {sample}"
            );
            assert_eq!(
                ended.as_deref(),
                sample["ended"].as_str(),
                "{pin}: {sample}"
            );
            checked += 1;
        }
    }
    assert!(checked > 0);
}
