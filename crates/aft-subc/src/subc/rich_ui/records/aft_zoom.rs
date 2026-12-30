use super::{fields, registry::Build};
use aft_tools::capture::{Facts, ZoomFacts};
use cortexkit_role_tool_display::{canonical_body, FieldKind, RecordSchema};
use serde_json::{json, Map, Value};
use std::path::Path;

pub(super) fn schema() -> RecordSchema {
    let mut schema = RecordSchema::new(
        "aft/zoom/1",
        1,
        [
            ("path", FieldKind::ProjectPath),
            ("targetCount", FieldKind::Integer),
            ("symbols", FieldKind::Label),
            ("symbolCount", FieldKind::Integer),
            ("coverage", FieldKind::Code),
            ("cutReasons", FieldKind::Code),
        ]
        .into_iter()
        .map(|(name, kind)| (name.to_owned(), kind))
        .collect(),
    );
    fields::add_file_origin_schema(&mut schema, Some("absolutePath"));
    schema
}

pub(super) fn build(input: Build<'_>) -> Option<Value> {
    let Some(Facts::Zoom(mut facts)) = input.facts else {
        return input.stub();
    };
    let body = input.body.as_object_mut()?;
    if input.consent_denied {
        body.insert("reason".into(), json!("consent"));
    }
    body.insert("targetCount".into(), json!(facts.target_count));
    if facts.symbol_count != 0 {
        body.insert("symbolCount".into(), json!(facts.symbol_count));
    }
    if let Some(path) = facts.project_path.as_deref().and_then(|path| {
        fields::project_relative(fields::Target::Local(Path::new(path)), input.root)
    }) {
        fields::set_file_path(body, ("path", "absolutePath"), path);
    }
    if !input.error {
        body.insert(
            "coverage".into(),
            json!(if facts.complete {
                "complete"
            } else {
                "incomplete"
            }),
        );
        let cuts: Vec<_> = [(facts.bytes_cut, "bytes"), (facts.time_cut, "time_limit")]
            .into_iter()
            .filter_map(|(cut, reason)| cut.then_some(reason))
            .collect();
        if !cuts.is_empty() {
            body.insert("cutReasons".into(), json!(cuts));
        }
    }
    if !facts.symbols.is_empty() && !facts.symbols_lost {
        body.insert("symbols".into(), json!(std::mem::take(&mut facts.symbols)));
    }
    let left = facts.symbols_lost || !fields::fit_record(body).is_empty();
    (!input.error)
        .then(|| detail(facts, left, input.detail_limit))
        .flatten()
}

fn detail(facts: ZoomFacts, left: bool, limit: usize) -> Option<Value> {
    let mut targets = facts.targets;
    let mut omitted = facts.omitted_items;
    if facts.requests_lost {
        for target in &mut targets {
            if target["requested"].is_array() {
                target.as_object_mut()?.remove("requested");
            }
        }
    }
    let mut detail = Map::new();
    mark(&mut detail, left, facts.requests_lost, omitted);
    detail.insert("targets".into(), Value::Array(targets));
    if bytes(&detail) <= limit {
        return Some(Value::Object(detail));
    }

    // Reserve room for cut markers before allocating any of the result budget.
    targets = pop_array(&mut detail, "targets");
    mark(&mut detail, left, true, usize::MAX);
    detail.insert("targets".into(), json!([]));
    let mut remaining = limit.checked_sub(bytes(&detail))?;
    let mut rows = Vec::new();
    let mut request_bytes = 0usize;
    let mut drop_names = facts.requests_lost;
    for mut target in targets {
        let row = target.as_object_mut()?;
        let requested = row.remove("requested");
        let files = row.insert("files".into(), json!([]));
        let size = bytes(row) + usize::from(!rows.is_empty());
        if !pay(&mut remaining, size) {
            omitted += 1;
            drop_names |= requested.is_some_and(|request| request.is_array());
            continue;
        }
        if let Some(request) = requested.as_ref() {
            let size = member_size("requested", request);
            if request.is_array() {
                request_bytes += size;
            } else if pay(&mut remaining, size) {
                row.insert("requested".into(), request.clone());
            } else {
                omitted += 1;
            }
        }
        rows.push((target, requested, files));
    }
    drop_names |= !pay(&mut remaining, if drop_names { 0 } else { request_bytes });
    let targets = rows
        .into_iter()
        .map(|(mut target, requested, files)| {
            if let Some(request) = requested.filter(Value::is_array) {
                if drop_names {
                    omitted += 1;
                } else {
                    target["requested"] = request;
                }
            }
            if let Some(Value::Array(files)) = files {
                target["files"] = Value::Array(fit_files(files, &mut remaining, &mut omitted));
            }
            target
        })
        .collect();
    mark(&mut detail, left, drop_names, omitted);
    detail.insert("targets".into(), Value::Array(targets));
    Some(Value::Object(detail))
}

fn fit_files(files: Vec<Value>, remaining: &mut usize, omitted: &mut usize) -> Vec<Value> {
    let mut kept = Vec::new();
    for mut file in files {
        let Some(row) = file.as_object_mut() else {
            continue;
        };
        let symbols = pop_array(row, "symbols");
        row.insert("symbols".into(), json!([]));
        if !pay(remaining, bytes(row) + usize::from(!kept.is_empty())) {
            *omitted += 1;
            continue;
        }
        let mut shown = Vec::new();
        for symbol in symbols {
            let size = symbol.as_object().map_or(usize::MAX, bytes);
            if pay(
                remaining,
                size.saturating_add(usize::from(!shown.is_empty())),
            ) {
                shown.push(symbol);
            } else {
                *omitted += 1;
            }
        }
        file["symbols"] = Value::Array(shown);
        kept.push(file);
    }
    kept
}

fn pop_array(body: &mut Map<String, Value>, key: &str) -> Vec<Value> {
    match body.remove(key) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn pay(remaining: &mut usize, size: usize) -> bool {
    if let Some(rest) = remaining.checked_sub(size) {
        *remaining = rest;
        true
    } else {
        false
    }
}

fn bytes(body: &Map<String, Value>) -> usize {
    canonical_body(body).map_or(usize::MAX, |v| v.len())
}

fn member_size(key: &str, value: &Value) -> usize {
    // Replace the wrapping braces with the comma separating the new member.
    bytes(&Map::from_iter([(key.to_owned(), value.clone())])).saturating_sub(1)
}

fn mark(body: &mut Map<String, Value>, left: bool, drop_names: bool, omitted: usize) {
    for key in ["recordMoved", "recordOmitted", "truncated", "omittedItems"] {
        body.remove(key);
    }
    if left {
        let marker = if drop_names {
            "recordOmitted"
        } else {
            "recordMoved"
        };
        body.insert(marker.into(), json!(["symbols"]));
    }
    if omitted != 0 || drop_names {
        body.insert("truncated".into(), json!(true));
    }
    if omitted != 0 {
        body.insert("omittedItems".into(), json!(omitted));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subc::rich_ui::{display, outbox, records};
    use cortexkit_role_tool_display::{
        schema::{validate_detail, validate_record},
        validate_write, DisplayKind, DisplayWrite,
    };

    fn build_facts(facts: ZoomFacts, root: &Path, error: bool) -> (Value, Option<Value>) {
        let mut record = json!({"outcome":if error { "error" } else { "success" }, "durationMs":0});
        if error {
            record["reason"] = json!("failed");
        }
        let limit = display::detail_byte_limit() as usize;
        let detail = build(Build {
            body: &mut record,
            root,
            arguments: &Value::Null,
            facts: Some(Facts::Zoom(facts)),
            detail_limit: limit,
            error,
            consent_denied: false,
        });
        assert_valid(
            DisplayKind::Record,
            &record,
            "zoom-key",
            &display::test_record_pin("zoom"),
        );
        if let Some(detail) = &detail {
            assert_valid(
                DisplayKind::Detail,
                detail,
                "zoom-key",
                &display::test_record_pin("zoom"),
            );
            assert_eq!(
                records::cut_detail(detail.clone(), limit).as_ref(),
                Some(detail)
            );
        }
        (record, detail)
    }

    fn assert_valid(kind: DisplayKind, value: &Value, call_key: &str, pin: &str) {
        let body = value.as_object().unwrap();
        match kind {
            DisplayKind::Record => validate_record(body, &schema()).unwrap(),
            DisplayKind::Detail => validate_detail(body).unwrap(),
            _ => unreachable!(),
        }
        let write = DisplayWrite::new(
            subc_protocol::Principal::Direct,
            call_key,
            kind,
            pin,
            body.clone(),
        );
        assert_eq!(
            validate_write(&write, &outbox::ceilings()).unwrap(),
            canonical_body(body).unwrap()
        );
    }

    fn with_requests(requests: &[Vec<String>]) -> ZoomFacts {
        let targets = requests
            .iter()
            .enumerate()
            .map(|(index, requested)| {
                let path = format!("f{index}.rs");
                json!({
                    "target":path, "status":"shown", "requested":requested,
                    "files":[{"path":path,"status":"shown","symbols":[{
                        "kind":"function","name":"small","startLine":1,"endLine":2
                    }]}]
                })
            })
            .collect();
        ZoomFacts {
            target_count: requests.len(),
            project_path: (requests.len() == 1).then(|| "f0.rs".to_owned()),
            symbols: requests.concat(),
            targets,
            complete: true,
            ..ZoomFacts::default()
        }
    }

    #[test]
    fn zoom_record_moves_kind_invalid_symbol_list_without_changing_its_names() {
        let names = (0..65).map(|i| format!("symbol_{i}")).collect::<Vec<_>>();
        let (record, detail) = build_facts(with_requests(&[names.clone()]), Path::new("."), false);
        let detail = detail.unwrap();
        assert!(record.get("symbols").is_none());
        assert_eq!(record["path"], "f0.rs");
        assert_eq!(record["targetCount"], 1);
        assert_eq!(detail["recordMoved"], json!(["symbols"]));
        assert_eq!(detail["targets"][0]["requested"], json!(names));
        assert!(detail.get("symbols").is_none());
    }

    #[test]
    fn zoom_record_moves_aggregate_symbol_overflow_as_per_target_requests() {
        let requests = [vec!["🦀".repeat(100); 32], vec!["🫧".repeat(100); 32]];
        let original = json!(requests.concat());
        assert!(FieldKind::Label.validate(&original));
        assert!(bytes(&Map::from_iter([("symbols".into(), original)])) > 16 * 1024);
        let (record, detail) = build_facts(with_requests(&requests), Path::new("."), false);
        let detail = detail.unwrap();
        assert!(record.get("symbols").is_none());
        assert!(record.get("path").is_none());
        assert_eq!(record["targetCount"], 2);
        assert_eq!(detail["recordMoved"], json!(["symbols"]));
        assert_eq!(detail["targets"][0]["requested"], json!(requests[0]));
        assert_eq!(detail["targets"][1]["requested"], json!(requests[1]));
        assert!(detail.get("symbols").is_none());

        let (record, _) = build_facts(with_requests(&[requests.concat()]), Path::new("."), false);
        assert_eq!(record["path"], "f0.rs");
        assert_eq!(record["targetCount"], 1);

        display::with_detail_byte_limit_for_test(1024, || {
            let (record, detail) = build_facts(with_requests(&requests), Path::new("."), false);
            let detail = detail.unwrap();
            assert!(record.get("symbols").is_none());
            assert!(detail.get("recordMoved").is_none());
            assert_eq!(detail["recordOmitted"], json!(["symbols"]));
            for entry in detail["targets"].as_array().unwrap() {
                assert!(entry.get("requested").is_none());
                assert_eq!(entry["files"][0]["symbols"][0]["name"], "small");
            }
            assert_eq!(detail["truncated"], true);
        });

        // All requests fit, but the result does not. Keep requests before results.
        let mut facts = with_requests(&requests);
        facts.targets[0]["files"][0]["symbols"][0]["name"] = json!("z".repeat(4096));
        display::with_detail_byte_limit_for_test(27_000, || {
            let (_, detail) = build_facts(facts, Path::new("."), false);
            let detail = detail.unwrap();
            assert_eq!(detail["recordMoved"], json!(["symbols"]));
            assert_eq!(detail["targets"][0]["requested"], json!(requests[0]));
            assert_eq!(detail["targets"][1]["requested"], json!(requests[1]));
            assert_eq!(detail["truncated"], true);
            assert_eq!(detail["omittedItems"], 1);
            assert!(detail.get("omittedBytes").is_none());
        });

        let (record, detail) = build_facts(with_requests(&requests), Path::new("."), true);
        assert_eq!(record["outcome"], "error");
        assert!(record.get("symbols").is_none());
        assert!(detail.is_none());
    }

    #[test]
    fn zoom_record_line_range_keeps_request_separate_from_clamped_result() {
        let (dir, root) = crate::subc::test_support::test_root("zoom-record-lines");
        let path = dir.path().join("range.txt");
        std::fs::write(&path, "first\nsecond\nthird\n").unwrap();
        let ctx = crate::subc::test_support::inspect_context(root.as_path());
        let request = serde_json::from_value(json!({
            "id":"range", "command":"zoom", "file":path, "start_line":2, "end_line":20,
        }))
        .unwrap();
        let slot = aft_tools::capture::Slot::new(display::detail_byte_limit() as usize);
        let response = {
            let _guard = aft_tools::capture::enter(Some(slot.clone()));
            crate::commands::zoom::handle_zoom(&request, &ctx)
        };
        assert!(response.success, "{:?}", response.data);
        let Some(Facts::Zoom(facts)) = slot.take() else {
            panic!("missing zoom facts")
        };
        let (record, detail) = build_facts(facts, root.as_path(), false);
        let detail = detail.unwrap();
        assert_eq!(record["path"], "range.txt");
        assert_eq!(record["targetCount"], 1);
        assert!(record.get("symbols").is_none());
        assert!(detail.get("recordMoved").is_none());
        assert!(detail.get("recordOmitted").is_none());
        assert_eq!(
            detail["targets"][0]["requested"],
            json!({"startLine":2,"endLine":20})
        );
        assert_eq!(detail["targets"][0]["files"][0]["symbols"][0]["endLine"], 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn zoom_record_registered_aliases_keep_normalized_entries_and_reply_bytes() {
        use crate::run_tool_call::{
            run_tool_call, ToolCallContext, ToolCallOutcome, ToolCallResult,
        };
        use crate::subc::{self, test_support, tool_provider::LedgerEdge, wire};
        use std::sync::Arc;
        use subc_protocol::tool_call::ToolCallRequest;

        let (_dir, root) = test_support::test_root("zoom-record-batch");
        let root_path = root.as_path();
        std::fs::write(
            root_path.join("fixture.rs"),
            "fn alpha() {}\nfn beta() {}\n",
        )
        .unwrap();
        let mut route = test_support::route_identity(&root, "zoom-record-batch");
        let data = Arc::get_mut(&mut route.0).unwrap();
        data.role = subc::tool_provider::RouteRole::ToolProviderV1;
        let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut data.spawn_principal
        else {
            panic!("expected a bound route")
        };
        *principal_id = Some("reserved:broca".into());
        let args = json!({
            "target":"fixture.rs", "symbols":"alpha",
            "batch":[{"symbols":"never_parsed"}],
            "targets":[{"target":"fixture.rs", "symbols":["`beta` — pasted menu", "missing"]}]
        });
        let context = ToolCallContext {
            project_root: root_path.to_owned(),
            request_id: "zoom-fixture".into(),
            ..Default::default()
        };
        let invoke = || {
            let ctx = test_support::inspect_context(root_path);
            let ToolCallOutcome::Unary(result) = run_tool_call(
                "zoom",
                args.clone(),
                &Default::default(),
                &context,
                &ctx,
                &|request, ctx| crate::commands::zoom::handle_zoom(&request, ctx),
                None,
                None,
            );
            assert!(result.response.success, "{:?}", result.response.data);
            result
        };
        let encoded = |result: &ToolCallResult| {
            [false, true].map(|negotiated| {
                let mut policy = wire::ToolResponsePolicy::for_retention();
                policy.tool_result_body = negotiated;
                let mut frame = wire::build_tool_response_frame(
                    subc::PROTOCOL_VERSION,
                    subc::route_key(1, 1),
                    1,
                    subc::control_flags(),
                    result,
                    policy,
                )
                .unwrap();
                frame.project_tool_result().unwrap();
                frame.frame.body
            })
        };
        let golden = encoded(&invoke());
        let mut first = None;
        for name in ["aft_zoom", "zoom"] {
            let pin = display::test_record_pin(name);
            let key = LedgerEdge::key(&route, name);
            let mut call = ToolCallRequest::new(name, args.clone());
            call.call_key = Some(name.into());
            call.schema_pin = Some(pin.clone());
            let mut sink = display::with_test_resolver(|| {
                display::RoutedTestSink::capture(&key, &route, &call)
            });
            let (result, facts) = {
                let _guard = display::enter(Some(&key));
                let slot = aft_tools::capture::current()
                    .unwrap_or_else(|| panic!("{name} was not admitted under {pin}"));
                let result = invoke();
                let Some(Facts::Zoom(facts)) = slot.take() else {
                    panic!("missing zoom facts")
                };
                slot.store(Facts::Zoom(facts.clone()));
                (result, facts)
            };
            assert_eq!(encoded(&result), golden);
            // The routed sink exposes only summaries; validate the detail
            // from a copy of the exact facts used by publication.
            let (_, detail) = build_facts(facts, root_path, false);
            let detail = detail.unwrap();
            display::handler_ready(Some(&key), &result.response);
            display::reply(&key, false, false, None);
            let mut record = sink.next_summary(DisplayKind::Record).await;
            assert_valid(DisplayKind::Record, &record, name, &pin);
            assert_valid(DisplayKind::Detail, &detail, name, &pin);
            assert_eq!(record["targetCount"], 3);
            assert_eq!(record["coverage"], "incomplete");
            assert_eq!(record["symbols"], json!(["alpha", "beta", "missing"]));
            assert_eq!(record["symbolCount"], 3);
            assert!(record.get("path").is_none());
            let entries = detail["targets"].as_array().unwrap();
            assert_eq!(entries.len(), 3);
            assert_eq!(entries[0]["target"], "fixture.rs");
            assert_eq!(entries[0]["status"], "shown");
            assert_eq!(entries[0]["requested"], json!(["alpha"]));
            assert_eq!(entries[0]["files"][0]["symbols"][0]["name"], "alpha");
            assert_eq!(entries[1]["status"], "error");
            assert!(entries[1].get("target").is_none());
            assert!(entries[1].get("requested").is_none());
            assert_eq!(entries[2]["target"], "fixture.rs");
            assert_eq!(entries[2]["status"], "partial");
            assert_eq!(entries[2]["requested"], json!(["beta", "missing"]));
            assert_eq!(entries[2]["files"][0]["status"], "partial");
            assert_eq!(
                entries[2]["files"][0]["symbols"],
                json!([
                    {"name":"beta", "kind":"function", "startLine":2, "endLine":2}
                ])
            );
            assert!(!record.to_string().contains(&*root_path.to_string_lossy()));
            assert!(!detail.to_string().contains(&*root_path.to_string_lossy()));
            record.as_object_mut().unwrap().remove("durationMs");
            if let Some(first) = &first {
                assert_eq!(first, &(record, detail));
            } else {
                first = Some((record, detail));
            }
        }
    }
}
