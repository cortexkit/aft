use super::{fields, object, registry::Build};
use aft_tools::capture::Facts;
use cortexkit_role_tool_display::{FieldKind, RecordSchema};
use serde_json::{json, Value};

pub(super) fn schema() -> RecordSchema {
    use FieldKind::{Code, Integer, Label, ProjectPath};
    let mut schema = RecordSchema::new(
        "aft/search/1",
        1,
        [
            ("query", Label),
            ("folder", ProjectPath),
            ("shownResults", Integer),
            ("shownFiles", Integer),
            ("totalResults", Integer),
            ("totalFiles", Integer),
            ("totalResultsLowerBound", Integer),
            ("totalFilesLowerBound", Integer),
            ("coverage", Code),
            ("offset", Integer),
            ("cutReasons", Code),
        ]
        .into_iter()
        .map(|(key, kind)| (key.to_owned(), kind))
        .collect(),
    );
    fields::add_file_origin_schema(&mut schema, Some("absoluteFolder"));
    schema
}

pub(super) fn build(input: Build<'_>) -> Option<Value> {
    if let Some(query) = input.arguments["query"]
        .as_str()
        .filter(|query| !query.is_empty())
    {
        input.body["query"] = json!(query);
    }
    if let Some(folder) = input.arguments["path"]
        .as_str()
        .map(str::trim)
        .and_then(|path| fields::project_relative(fields::classify_target(path, false), input.root))
    {
        fields::set_file_path(
            input.body.as_object_mut()?,
            ("folder", "absoluteFolder"),
            folder,
        );
    }

    if input.error {
        fields::fit_record(input.body.as_object_mut().unwrap());
        return input.stub();
    }
    let Some(Facts::Search(facts)) = input.facts else {
        // A registered synthetic reply used to exercise the resolver can
        // publish without running a handler. It has no search counts.
        fields::fit_record(input.body.as_object_mut().unwrap());
        return input.stub();
    };

    let body = input.body;
    body["shownResults"] = json!(facts.shown_results);
    body["shownFiles"] = json!(facts.shown_files);
    if facts.complete && !facts.more_available && !facts.engine_capped {
        body["coverage"] = json!("complete");
        body["totalResults"] = json!(facts.result_count);
        body["totalFiles"] = json!(facts.file_count);
    } else {
        body["coverage"] = json!("incomplete");
        body["totalResultsLowerBound"] = json!(facts.result_count);
        body["totalFilesLowerBound"] = json!(facts.file_count);
    }
    if let Some(offset) = offset(&input.arguments["offset"]) {
        body["offset"] = json!(offset);
    }
    let mut reasons = Vec::new();
    if facts.more_available {
        reasons.push("rows");
    }
    if facts.shown_results < facts.result_count {
        reasons.push("bytes");
    }
    if facts.engine_capped {
        reasons.push("store_cap");
    }
    if !reasons.is_empty() {
        body["cutReasons"] = json!(reasons);
    }

    let leaving = fields::fit_record(body.as_object_mut().unwrap());
    let mut detail = object(json!({"files": []}));
    if !leaving.is_empty() {
        // Moving the input may displace every result. Reserve the cut markers
        // for that case, then let the detail writer report the actual loss.
        if facts.shown_results != 0 {
            detail.insert("truncated".into(), json!(true));
            detail.insert("omittedItems".into(), json!(facts.shown_results));
        }
        detail = fields::move_record_fields(detail, leaving, input.detail_limit)?;
        detail.remove("truncated");
        detail.remove("omittedItems");
    }
    facts.detail(detail, input.detail_limit)
}

fn offset(value: &Value) -> Option<u64> {
    // The search translator also accepts integral numeric strings.
    value
        .as_u64()
        .or_else(|| {
            let value = value.as_str()?.parse::<f64>().ok()?;
            (value.fract() == 0.0 && value > 0.0).then_some(value as u64)
        })
        .filter(|offset| *offset != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Response;
    use aft_tools::capture::SearchFacts;
    use std::path::Path;

    fn record(data: Value, arguments: Value, limit: usize) -> (Value, Value) {
        let root = Path::new(".");
        let facts = SearchFacts::from_response(&Response::success("search", data), root, limit)
            .expect("finished search facts");
        let mut body = json!({"durationMs":0,"outcome":"success"});
        let detail = build(Build {
            body: &mut body,
            arguments: &arguments,
            root,
            facts: Some(Facts::Search(facts)),
            detail_limit: limit,
            error: false,
            consent_denied: false,
        })
        .expect("search detail");
        assert_eq!(
            super::super::cut_detail(detail.clone(), limit),
            Some(detail.clone())
        );
        (body, detail)
    }

    #[test]
    fn budget_and_more_available_report_lower_bounds_not_the_envelope_total() {
        let (body, detail) = record(
            json!({
                "results": [
                    {"file":"z.rs","name":"symbol","kind":"Function","source":"anchored",
                     "location":"line range","start_line":1,"end_line":2,"snippet":"a\nb"},
                    {"file":"a.rs","name":"a","kind":"FileSummary","source":"semantic"},
                    {"file":"z.rs","name":"line","kind":"FileSummary","source":"lexical",
                     "location":"matching line","start_line":6,"end_line":6,"snippet":"needle"},
                ],
                "result_count":3,"rendered_results":2,"complete":true,
                "more_available":true,"engine_capped":false,
                "results_list_envelope":{"shown":2,"total":{"kind":"exact","value":3}}
            }),
            json!({"query":"needle","offset":"2"}),
            1024,
        );
        assert_eq!(
            body,
            json!({
                "durationMs":0,"outcome":"success","query":"needle","offset":2,
                "shownResults":2,"shownFiles":1,"coverage":"incomplete",
                "totalResultsLowerBound":3,"totalFilesLowerBound":2,"cutReasons":["rows","bytes"],
            })
        );
        assert_eq!(detail["files"].as_array().unwrap().len(), 1);
        assert_eq!(detail["files"][0]["path"], "z.rs");
        assert_eq!(detail["files"][0]["results"][0]["name"], "line");
        assert_eq!(detail["files"][0]["results"][1]["name"], "symbol");
    }

    #[test]
    fn complete_empty_search_has_exact_zero_counts_without_cut_reasons() {
        let (body, detail) = record(
            json!({"results":[],"result_count":0,
            "complete":true,"more_available":false,"engine_capped":false}),
            json!({"query":"no_such_match"}),
            256,
        );
        assert_eq!(
            body,
            json!({"durationMs":0,"outcome":"success","query":"no_such_match",
            "shownResults":0,"shownFiles":0,"coverage":"complete","totalResults":0,"totalFiles":0})
        );
        assert_eq!(detail, json!({"files":[]}));
    }

    #[test]
    fn detail_budget_keeps_moved_query_before_rows_and_marks_unvisited_results() {
        let small = json!({"file":"a.rs","name":"a","kind":"Function","source":"exact",
            "location":"line range","start_line":1,"end_line":1});
        let large = json!({"file":"b.rs","name":"🦀".repeat(500),"kind":"Function","source":"semantic",
            "location":"line range","start_line":1,"end_line":1});
        let (body, detail) = record(
            json!({"results":[small, large, large],"result_count":3,
            "complete":true,"more_available":false,"engine_capped":false}),
            json!({"query":" leading space"}),
            256,
        );
        assert!(body.get("query").is_none());
        assert!(body.get("cutReasons").is_none());
        assert_eq!(body["shownResults"], 3);
        assert_eq!(detail["query"], " leading space");
        assert_eq!(detail["recordMoved"], json!(["query"]));
        assert_eq!(detail["files"].as_array().unwrap().len(), 1);
        assert_eq!(detail["files"][0]["path"], "a.rs");
        assert_eq!(detail["truncated"], true);
        assert_eq!(detail["omittedItems"], 2);
        assert!(detail.get("omittedBytes").is_none());
    }
}
