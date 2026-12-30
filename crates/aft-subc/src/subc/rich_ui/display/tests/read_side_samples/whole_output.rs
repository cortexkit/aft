use super::{file_pages::evaluated, *};

fn code(page: &Value) -> Option<&str> {
    page["page"]
        .as_array()?
        .iter()
        .find_map(|node| node["props"]["codeString"].as_str())
}

#[test]
fn whole_output_fixtures_cover_every_reply_line_that_the_page_hides() {
    let project = Project::new();
    let mut hidden = Vec::new();
    for case in cases::searches(&project)
        .into_iter()
        .chain(cases::structure(&project))
    {
        let sample = case.sample();
        if sample["detail"]["wholeOutput"] != true {
            let page = evaluated(case.tool, sample);
            assert_eq!(code(&page), Some(case.reply.as_str()), "{}", case.name);
            continue;
        }
        hidden.push(case.name);
        let page = evaluated(case.tool, sample);
        assert_eq!(code(&page), None, "{}: {page}", case.name);
        let mut lines = Vec::new();
        for node in page["page"].as_array().unwrap() {
            let props = &node["props"];
            lines.extend(props["title"].as_str().map(str::to_owned));
            for row in props["rows"].as_array().into_iter().flatten() {
                let label = row["label"].as_str().unwrap();
                if let Some(range) = row["detail"].as_str() {
                    // The outline text puts both endpoints after the label;
                    // the page displays the same range in a separate column.
                    let (start, end) = range.split_once('–').unwrap_or((range, range));
                    lines.extend(format!("{label} {start}:{end}").lines().map(str::to_owned));
                } else {
                    lines.extend(label.lines().map(str::to_owned));
                }
            }
            for group in props["groups"].as_array().into_iter().flatten() {
                lines.push(group["title"].as_str().unwrap().to_owned());
                for hit in group["lines"].as_array().unwrap() {
                    lines.push(format!("{}: {}", hit["n"], hit["text"].as_str().unwrap()));
                }
            }
        }
        // The page header presents these counts separately from the rows.
        let counts = [
            "Found 3 matches in 1 file",
            "Found 0 matches in 0 files",
            "1 file matching **/*.rs",
            "0 files matching **/*.zig",
            "Found 0 results.",
        ];
        for line in case.reply.lines().filter(|line| !line.trim().is_empty()) {
            assert!(
                lines.iter().any(|shown| shown.trim() == line.trim()) || counts.contains(&line),
                "{}: hidden reply line {line:?} has no page row: {page}",
                case.name
            );
        }
    }
    for case in ["grep-matches", "glob-files", "outline-file"] {
        assert!(
            hidden.contains(&case),
            "missing positive fixture: {case}; got {hidden:?}"
        );
    }
}

#[test]
fn whole_output_pages_keep_unrepresented_notes_without_a_cut_message() {
    let file = json!({"path":"src/display.rs","hits":[{"line":1,"text":"fn publish() {}"}]});
    for (tool, input, detail, note) in [
        (
            "grep",
            json!({"pattern":"fn "}),
            json!({"files":[file]}),
            "Counted only, not shown: 12 lines in 1 file.",
        ),
        (
            "grep",
            json!({"pattern":"fn "}),
            json!({"files":[file]}),
            "Not searched (ignore rules): build/ in this folder.",
        ),
        (
            "grep",
            json!({"pattern":"fn "}),
            json!({"files":[file]}),
            "Search stopped at its time budget before all files were read.",
        ),
        (
            "grep",
            json!({"pattern":"fn "}),
            json!({"files":[file]}),
            "Index skipped 1 unreadable folder.",
        ),
        (
            "grep",
            json!({"pattern":"fn "}),
            json!({"files":[file]}),
            "Fallback directory walk skipped 1 foreign filesystem mount.",
        ),
        (
            "grep",
            json!({"pattern":"fn "}),
            json!({"files":[{"path":"src/display.rs","hits":[{"line":1,"text":"fn publish…","cut":true}]}]}),
            "src/display.rs\n1: fn publish…",
        ),
        (
            "glob",
            json!({"pattern":"*.rs"}),
            json!({"names":["src/display.rs"]}),
            "1 indexed file was not on disk in this checkout.",
        ),
        (
            "glob",
            json!({"pattern":"*.rs"}),
            json!({"names":["src/display.rs"]}),
            "Fallback directory walk stopped early.",
        ),
        (
            "outline",
            json!({"target":"src","files":true}),
            json!({"targets":[{"files":[{"path":"src/display.rs","symbols":[]}]}]}),
            "src/display.rs (Rust, 3 symbols, 40 lines)",
        ),
        (
            "search",
            json!({"query":"publish"}),
            json!({"files":[{"path":"src/display.rs","results":[{"startLine":1,"snippet":"fn publish() {}"}]}]}),
            "Pattern matched 1 file.",
        ),
        (
            "search",
            json!({"query":"publish"}),
            json!({"files":[]}),
            "semantic: off",
        ),
        (
            "search",
            json!({"query":"publish"}),
            json!({"files":[]}),
            "semantic: building",
        ),
        (
            "search",
            json!({"query":"publish"}),
            json!({"files":[]}),
            "1 closed path was left out.",
        ),
        (
            "search",
            json!({"query":"publish"}),
            json!({"files":[{"path":"src/display.rs","results":[{"startLine":1,"clipped":true,"snippet":"fn publish…"}]}]}),
            "Zoom any result for full source.",
        ),
    ] {
        let mut detail = detail;
        detail["root"] = json!("/example/project");
        let page = evaluated(
            tool,
            json!({"input":input,"record":{"outcome":"success"},"detail":detail,"output":note}),
        );
        assert_eq!(code(&page), Some(note), "{page}");
        assert!(
            !page["page"]
                .to_string()
                .contains("only in the output below"),
            "{page}"
        );
    }
}

#[test]
fn whole_output_pages_keep_text_past_their_own_list_caps() {
    let path = "src/a.rs";
    let symbol = json!({"label":"fn a() {}","startLine":1,"endLine":1});
    for (tool, input, detail) in [
        (
            "grep",
            json!({"pattern":"a"}),
            json!({"files":vec![json!({"path":path,"hits":[]}); 201]}),
        ),
        (
            "search",
            json!({"query":"a"}),
            json!({"files":vec![json!({"path":path,"results":[]}); 201]}),
        ),
        (
            "glob",
            json!({"pattern":"*.rs"}),
            json!({"names":vec![path; 501]}),
        ),
        (
            "outline",
            json!({"target":path}),
            json!({"targets":[{"files":[{"path":path,"symbols":vec![symbol; 501]}]}]}),
        ),
    ] {
        let mut detail = detail;
        detail["root"] = json!("/example/project");
        detail["wholeOutput"] = json!(true);
        let page = evaluated(
            tool,
            json!({"input":input,"record":{"outcome":"success"},"detail":detail,"output":"all rows"}),
        );
        assert_eq!(code(&page), Some("all rows"), "{tool}");
        assert!(
            page["page"]
                .to_string()
                .contains("only in the output below"),
            "{tool}"
        );
    }
}
