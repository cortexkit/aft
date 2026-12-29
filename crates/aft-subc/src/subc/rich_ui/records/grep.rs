use super::{fields, registry::Build};
use aft_tools::capture::{Facts, GrepFacts};
use cortexkit_role_tool_display::{canonical_body, FieldKind, RecordSchema};
use serde_json::{json, Map, Value};

pub(super) fn schema() -> RecordSchema {
    use FieldKind::{Code, Integer, Label, ProjectPath};
    RecordSchema::new(
        "aft/grep/1",
        1,
        [
            ("pattern", Label),
            ("folder", ProjectPath),
            ("shownFiles", Integer),
            ("shownHits", Integer),
            ("totalFiles", Integer),
            ("totalHits", Integer),
            ("totalHitsLowerBound", Integer),
            ("totalFilesLowerBound", Integer),
            ("coverage", Code),
            ("offset", Integer),
            ("cutReasons", Code),
        ]
        .into_iter()
        .map(|(key, kind)| (key.to_owned(), kind))
        .collect(),
    )
}

pub(super) fn build(input: Build<'_>) -> Option<Value> {
    let Build {
        body,
        arguments,
        root,
        facts,
        detail_limit,
        error,
        consent_denied,
    } = input;
    if let Some(pattern) = arguments.get("pattern").and_then(Value::as_str) {
        body["pattern"] = json!(pattern);
    }
    if error {
        if consent_denied {
            body["reason"] = json!("consent");
        }
        fields::fit_record(body.as_object_mut().unwrap());
        return None;
    }
    let Some(Facts::Grep(facts)) = facts else {
        fields::fit_record(body.as_object_mut().unwrap());
        return None;
    };
    if let Some(folder) = facts
        .folder
        .as_deref()
        .and_then(|path| fields::project_relative(fields::Target::Local(path), root))
    {
        body["folder"] = json!(folder);
    }
    body["shownFiles"] = json!(facts.shown_files);
    body["shownHits"] = json!(facts.shown_hits);
    if facts.complete {
        body["coverage"] = json!("complete");
        body["totalFiles"] = json!(facts.total_files);
        body["totalHits"] = json!(facts.total_hits);
    } else {
        body["coverage"] = json!("incomplete");
        body["totalHitsLowerBound"] = json!(facts.total_hits);
        // The row counts files as well as matches; both are floors here.
        body["totalFilesLowerBound"] = json!(facts.total_files);
    }
    if facts.offset != 0 {
        body["offset"] = json!(facts.offset);
    }
    if !facts.cut_reasons.is_empty() {
        body["cutReasons"] = json!(facts.cut_reasons);
    }
    let leaving = fields::fit_record(body.as_object_mut().unwrap());
    detail(facts, leaving, detail_limit)
}

fn detail(facts: GrepFacts, leaving: Vec<(&'static str, Value)>, limit: usize) -> Option<Value> {
    let mut base = Map::new();
    base.insert("files".into(), json!([]));
    if facts.counted_only_files != 0 {
        base.insert("countedOnlyFiles".into(), json!(facts.counted_only_files));
        base.insert("countedOnlyHits".into(), json!(facts.counted_only_hits));
    }
    if facts.omitted_items == 0 {
        // The carried byte charges include only entries, so add the enclosing
        // detail and array separators before taking the uncut page.
        let files_bytes = facts.files.iter().map(|file| file.bytes).sum::<usize>()
            + facts.files.len().saturating_sub(1);
        let mut detail = fields::move_record_fields(base.clone(), leaving.clone(), limit)?;
        if canonical_body(&detail).ok()?.len() + files_bytes <= limit {
            detail.insert(
                "files".into(),
                Value::Array(facts.files.into_iter().map(|file| file.body).collect()),
            );
            return Some(Value::Object(detail));
        }
    }

    // Reserve the largest omission count before allowing the input to move.
    // A detail cut is separate from the completeness of the rendered reply.
    let mut omitted =
        facts.omitted_items + facts.files.iter().map(|file| file.items).sum::<usize>();
    base.insert("truncated".into(), json!(true));
    base.insert("omittedItems".into(), json!(omitted));
    let mut detail = fields::move_record_fields(base, leaving, limit)?;
    let mut room = limit - canonical_body(&detail).ok()?.len();
    let mut files = Vec::new();
    for mut file in facts.files {
        let separator = usize::from(!files.is_empty());
        let cut = file.bytes + separator > room;
        if cut {
            let Some(hits) = file.body.get_mut("hits").and_then(Value::as_array_mut) else {
                break;
            };
            while file.bytes + separator > room {
                let Some(hit) = hits.pop() else { break };
                file.bytes -= serde_json::to_vec(&hit).ok()?.len() + usize::from(!hits.is_empty());
                file.items -= 1;
            }
            if hits.is_empty() {
                break;
            }
        }
        room -= file.bytes + separator;
        omitted -= file.items;
        files.push(file.body);
        if cut {
            break;
        }
    }
    detail.insert("files".into(), Value::Array(files));
    detail.insert("omittedItems".into(), json!(omitted));
    Some(Value::Object(detail))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::subc::*;
    use cortexkit_role_tool_display::{
        schema::{validate_detail, validate_record},
        validate_write, DisplayKind, DisplayWrite,
    };
    use rich_ui::display::{
        test_record_pin, with_detail_byte_limit_for_test, with_test_resolver, RoutedTestSink,
    };
    use subc_protocol::tool_call::ToolCallRequest;

    const PIN: &str = "aft-test-record:grep:1";

    fn route(root: &ProjectRootId, negotiated: bool) -> RouteIdentity {
        let mut route = test_support::route_identity(root, "grep-record");
        let data = Arc::get_mut(&mut route.0).unwrap();
        data.role = tool_provider::RouteRole::ToolProviderV1;
        data.tool_result_body = negotiated;
        let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut data.spawn_principal
        else {
            panic!("expected a bound route");
        };
        // Display registration needs a reserved principal. Classic runner
        // principals drop structuredContent, so use a non-runner principal.
        *principal_id = Some("reserved:prefrontal".into());
        route
    }

    fn call(name: &str, arguments: Value) -> ToolCallRequest {
        let mut call = ToolCallRequest::new("grep", arguments);
        call.call_key = Some(name.into());
        // A forwarded call can carry a separate display pin without using it
        // as a published tool schema pin for execution admission.
        call.origin = Some(
            subc_protocol::tool_call::CallOrigin::new(
                subc_protocol::Principal::Reserved {
                    module_id: "prefrontal".into(),
                },
                name,
            )
            .with_schema_pin(test_record_pin("grep")),
        );
        call
    }

    // Keep resolver and budget overrides on the admission thread. The handler
    // runs on the executor, and the keyed sink sees the proxy's publication.
    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        with_test_resolver(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(future)
        })
    }

    async fn exchange(
        root: &ProjectRootId,
        route: RouteIdentity,
        call: ToolCallRequest,
        expect_admission: bool,
    ) -> (WriterFrame, Vec<(DisplayKind, Value)>) {
        let key = tool_provider::LedgerEdge::key(&route, call.call_key.as_deref().unwrap());
        let mut sink = RoutedTestSink::observe(&key);
        let ctx = test_support::inspect_context(root.as_path());
        let storage = tempfile::tempdir().unwrap();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&storage.path().join("aft.db")).unwrap(),
        )));
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), ctx));
        let routes = HashMap::from([(route_key(41, 1), route)]);
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            7,
            serde_json::to_vec(&call).unwrap(),
        )
        .unwrap();
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame,
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (writer, mut replies) = mpsc::channel(8);
        let (edge, mut ready) = tool_provider::LedgerEdge::new();
        let (proxy, proxy_task) = edge.proxy(writer, executor.clone(), metrics.clone());
        let decoded = match edge.defer(decoded, &routes, &executor, &proxy, &metrics) {
            Ok(()) => {
                assert!(expect_admission);
                tokio::time::timeout(Duration::from_secs(30), ready.recv())
                    .await
                    .unwrap()
                    .expect("admitted grep")
            }
            Err(decoded) => {
                assert!(!expect_admission);
                decoded
            }
        };
        let (bash, _bash_rx) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        let (entries, _entries_rx) = mpsc::unbounded_channel();
        handle_tool_call(
            &proxy,
            &decoded.frame,
            None,
            decoded.confinement,
            decoded.phase_trace,
            &routes,
            &HashMap::new(),
            &ReclaimedRoutes::default(),
            &mut HashMap::new(),
            &executor,
            &Arc::default(),
            &Arc::new(PendingDeferredSetups::default()),
            &Arc::new(Notify::new()),
            &PersistentCancelSignal::new(),
            &bash,
            &touch,
            &metrics,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut 1,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            |req, ctx| {
                let mut reply = crate::commands::grep::handle_grep(&req, ctx);
                if reply.success {
                    reply.data["search_ms"] = json!(1.25);
                }
                reply
            },
            &DeferredResponseSender {
                entries,
                wake: Default::default(),
            },
            false,
            1024 * 1024,
            &drain::ModuleDrainWindow::default(),
            None,
        )
        .await
        .unwrap();
        let mut reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        reply.project_tool_result().unwrap();
        drop(proxy);
        proxy_task.await.unwrap();
        let mut writes = Vec::new();
        while let Some(write) = sink.try_next_write() {
            writes.push(write);
        }
        for (kind, body) in &writes {
            validate(kind.clone(), body);
            assert!(!body
                .to_string()
                .contains(&root.as_path().display().to_string()));
        }
        (reply, writes)
    }

    fn validate(kind: DisplayKind, body: &Value) {
        let body = body.as_object().unwrap();
        match kind {
            DisplayKind::Record => validate_record(body, &schema()).unwrap(),
            DisplayKind::Detail => validate_detail(body).unwrap(),
            _ => panic!("unexpected {kind:?}"),
        };
        let write = DisplayWrite::new(
            subc_protocol::Principal::Direct,
            "grep-record",
            kind,
            PIN,
            body.clone(),
        );
        validate_write(&write, &rich_ui::outbox::ceilings()).unwrap();
    }

    #[test]
    fn grep_wire_golden() {
        let (_dir, root) = test_support::test_root("grep-record-golden");
        std::fs::write(root.as_path().join("witness.txt"), "é needle needle\n").unwrap();
        let success = r#"{"content":[{"type":"text","text":"witness.txt\n1: é needle needle\n\nFound 1 match in 1 file [index: fallback; searched 1 file directly]"}],"isError":false,"structuredContent":{"id":"subc-41-7","success":true,"text":"witness.txt\n1: é needle needle\n\nFound 1 match in 1 file [index: fallback; searched 1 file directly]","complete":true,"no_files_matched_scope":false,"skipped_foreign_mounts":0,"matches":[{"line":1,"column":3,"line_text":"é needle needle","match_text":"needle","file":"<root>/witness.txt"}],"rendered_matches":1,"offset":0,"output_byte_capped":false,"lines_truncated":0,"next_offset":null,"total_matches":1,"display_matches":1,"counted_matches":0,"counted_files":[],"files_searched":1,"files_read_directly":1,"files_with_matches":1,"index_status":"Fallback","truncated":false,"search_ms":1.25,"index":{"trigram":{"status":"unavailable","reason":"runtime_not_observed"}},"fallback":"filesystem"}}"#;
        let error = r#"{"content":[{"type":"text","text":"invalid regex: regex parse error:\n     \\q\n     ^^\nerror: unrecognized escape sequence"}],"isError":true,"structuredContent":{"id":"subc-41-7","success":false,"code":"invalid_pattern","message":"invalid regex: regex parse error:\n     \\q\n     ^^\nerror: unrecognized escape sequence","pattern":" \\q","text":"invalid regex: regex parse error:\n     \\q\n     ^^\nerror: unrecognized escape sequence"}}"#;
        for negotiated in [false, true] {
            for pattern in ["needle", " \\q"] {
                let call = call(
                    "grep-golden",
                    json!({"pattern": pattern, "path": "witness.txt"}),
                );
                let (reply, writes) = run(exchange(&root, route(&root, negotiated), call, true));
                assert_eq!(reply.header.ty, FrameType::Response);
                let bytes = String::from_utf8(reply.body.to_vec()).unwrap();
                let path_json = json!(root.as_path().join("witness.txt")).to_string();
                let normalized = bytes.replace(&path_json, r#""<root>/witness.txt""#);
                if pattern == "needle" {
                    assert_eq!(normalized, success);
                    assert_eq!(writes.len(), 2);
                } else {
                    let expected = if negotiated {
                        error.replace(
                            r#""isError":true,"#,
                            r#""isError":true,"errorCode":"invalid_pattern","#,
                        )
                    } else {
                        error.to_owned()
                    };
                    assert_eq!(normalized, expected);
                    assert_eq!(writes.len(), 1);
                    assert_eq!(writes[0].0, DisplayKind::Record);
                    assert_eq!(writes[0].1["outcome"], "error");
                    assert!(writes[0].1.get("pattern").is_none());
                    assert!(!writes[0]
                        .1
                        .to_string()
                        .contains("unrecognized escape sequence"));
                }
            }
        }
    }

    #[test]
    fn grep_registered_page_has_only_the_rendered_files_and_single_spans() {
        let (_dir, root) = test_support::test_root("grep-record-page");
        for (path, text) in [
            ("a.txt", "é 中 needle needle\nnot a match\nneedle\n"),
            ("b.txt", "needle middle\n"),
            ("c.txt", "last needle\n"),
        ] {
            let path = root.as_path().join(path);
            std::fs::write(&path, text).unwrap();
            // Grep orders files by modification time, then by path. Equal
            // times keep the expected path order when the writes straddle a
            // clock tick.
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000))
                .unwrap();
        }
        let (_, writes) = run(exchange(
            &root,
            route(&root, true),
            call("page", json!({"pattern":"needle", "path":root.as_path()})),
            true,
        ));
        assert_eq!(writes.len(), 2);
        let [(DisplayKind::Record, record), (DisplayKind::Detail, detail)] = writes.as_slice()
        else {
            panic!("{writes:?}")
        };
        assert_eq!(record["pattern"], "needle");
        assert_eq!(record["folder"], ".");
        assert_eq!(record["shownFiles"], 3);
        assert_eq!(record["shownHits"], 4);
        assert_eq!(record["totalFiles"], 3);
        assert_eq!(record["totalHits"], 4);
        assert_eq!(record["coverage"], "complete");
        assert!(record.get("cutReasons").is_none());
        assert_eq!(
            detail["files"],
            json!([
                {"path":"a.txt","hits":[{"line":1,"text":"é 中 needle needle","spans":[[7,13]]},{"line":3,"text":"needle","spans":[[0,6]]}]},
                {"path":"b.txt","hits":[{"line":1,"text":"needle middle","spans":[[0,6]]}]},
                {"path":"c.txt","hits":[{"line":1,"text":"last needle","spans":[[5,11]]}]}
            ])
        );

        let (_, writes) = run(exchange(
            &root,
            route(&root, true),
            call("past-end", json!({"pattern":"needle", "offset":9})),
            true,
        ));
        assert_eq!(writes[0].1["offset"], 9);
        assert_eq!(writes[0].1["shownHits"], 0);
        assert_eq!(writes[0].1["shownFiles"], 0);
        assert_eq!(writes[0].1["totalHits"], 4);
        assert!(writes[0].1.get("cutReasons").is_none());
        assert_eq!(writes[1].1["files"], json!([]));

        let (_, writes) = run(exchange(
            &root,
            route(&root, true),
            call("empty", json!({"pattern":"does_not_exist"})),
            true,
        ));
        assert_eq!(writes[0].1["outcome"], "success");
        assert_eq!(writes[0].1["coverage"], "complete");
        for key in ["shownHits", "shownFiles", "totalHits", "totalFiles"] {
            assert_eq!(writes[0].1[key], 0, "{key}");
        }
        assert_eq!(writes[1].1["files"], json!([]));

        let mut disabled = route(&root, true);
        Arc::get_mut(&mut disabled.0).unwrap().disabled_tools = Arc::new(vec!["grep".into()]);
        let (reply, writes) = run(exchange(
            &root,
            disabled,
            call("disabled", json!({"pattern":"needle"})),
            false,
        ));
        assert!(writes.is_empty());
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply["code"], "tool_disabled", "{reply}");
    }

    #[test]
    fn grep_detail_budget_marks_unvisited_hits_and_keeps_a_file_prefix() {
        let (_dir, root) = test_support::test_root("grep-record-budget");
        std::fs::write(
            root.as_path().join("one.txt"),
            "prefix needle \"é\"\n".repeat(10),
        )
        .unwrap();
        let limit = 260;
        let (_, writes) = with_detail_byte_limit_for_test(limit, || {
            run(exchange(
                &root,
                route(&root, true),
                call("detail-budget", json!({"pattern":"needle"})),
                true,
            ))
        });
        assert_eq!(writes[0].1["shownHits"], 10);
        assert!(writes[0].1.get("cutReasons").is_none());
        let value = &writes[1].1;
        let hits = value["files"][0]["hits"].as_array().unwrap();
        assert!(!hits.is_empty() && hits.len() < 10, "{value}");
        assert_eq!(hits[0]["line"], 1);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["omittedItems"], 10 - hits.len());
        assert!(value.get("omittedBytes").is_none());
        assert!(canonical_body(value.as_object().unwrap()).unwrap().len() <= limit as usize);
        assert_eq!(
            super::super::cut_detail(value.clone(), limit as usize).as_ref(),
            Some(value)
        );
    }

    #[test]
    fn grep_byte_cut_keeps_counted_files_and_offset_uses_aggregate() {
        let (_dir, root) = test_support::test_root("grep-record-counted");
        let line = format!("needle{}\n", "é".repeat(700));
        std::fs::write(root.as_path().join("source.txt"), line.repeat(400)).unwrap();
        std::fs::write(root.as_path().join("run.log"), "needle\n".repeat(12)).unwrap();
        let (reply, writes) = run(exchange(
            &root,
            route(&root, true),
            call("byte-cut", json!({"pattern":"needle"})),
            true,
        ));
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        let text = reply["content"][0]["text"].as_str().unwrap();
        let rows = text
            .lines()
            .filter(|line| {
                line.split_once(": ")
                    .is_some_and(|(number, _)| number.parse::<u32>().is_ok())
            })
            .count();
        assert!(rows > 0 && rows < 400, "{rows}");
        assert_eq!(writes[0].1["shownFiles"], 1);
        assert_eq!(writes[0].1["shownHits"], rows);
        assert_eq!(writes[0].1["totalHits"], 412);
        assert_eq!(writes[0].1["totalFiles"], 2);
        assert_eq!(
            writes[0].1["cutReasons"],
            json!(["rows", "bytes", "line_clipped"])
        );
        assert!(text.contains("run.log: 12 lines"));
        assert_eq!(
            writes[1].1["files"][0]["hits"].as_array().unwrap().len(),
            rows
        );
        assert_eq!(
            writes[1].1["files"][1],
            json!({"path":"run.log", "count":12})
        );

        let (reply, writes) = run(exchange(
            &root,
            route(&root, true),
            call("offset", json!({"pattern":"needle", "offset":399})),
            true,
        ));
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!(reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("12 lines in 1 file (listed with offset=0)"));
        assert_eq!(writes[0].1["offset"], 399);
        assert_eq!(writes[0].1["shownFiles"], 1);
        assert_eq!(writes[0].1["shownHits"], 1);
        assert_eq!(writes[1].1["countedOnlyFiles"], 1);
        assert_eq!(writes[1].1["countedOnlyHits"], 12);
        assert_eq!(writes[1].1["files"].as_array().unwrap().len(), 1);
        assert_eq!(writes[1].1["files"][0]["hits"][0]["line"], 400);
    }

    #[test]
    fn grep_builder_moves_a_kind_invalid_pattern_without_normalizing_it() {
        let root = Path::new(".");
        let pattern = " \tneedle ";
        for detail_limit in [40, 200] {
            let mut record = json!({"durationMs":0,"outcome":"success"});
            let detail = build(Build {
                body: &mut record,
                arguments: &json!({"pattern": pattern}),
                root,
                facts: Some(Facts::Grep(GrepFacts {
                    folder: Some(root.into()),
                    shown_files: 0,
                    shown_hits: 0,
                    total_hits: 0,
                    total_files: 0,
                    complete: true,
                    offset: 0,
                    cut_reasons: vec![],
                    files: vec![],
                    counted_only_files: 0,
                    counted_only_hits: 0,
                    omitted_items: 0,
                })),
                detail_limit,
                error: false,
                consent_denied: false,
            })
            .unwrap();
            assert!(record.get("pattern").is_none());
            if detail_limit == 40 {
                assert!(detail.get("pattern").is_none());
                assert_eq!(detail["recordOmitted"], json!(["pattern"]));
            } else {
                assert_eq!(detail["pattern"], pattern);
                assert_eq!(detail["recordMoved"], json!(["pattern"]));
            }
            validate(DisplayKind::Record, &record);
            validate(DisplayKind::Detail, &detail);
            assert!(canonical_body(detail.as_object().unwrap()).unwrap().len() <= detail_limit);
        }
    }

    #[test]
    fn grep_builder_uses_a_lower_bound_for_incomplete_searches() {
        let mut record = json!({"outcome":"success","durationMs":0});
        let detail = build(Build {
            body: &mut record,
            arguments: &json!({"pattern":"needle"}),
            root: Path::new("."),
            facts: Some(Facts::Grep(GrepFacts {
                folder: Some(".".into()),
                shown_files: 0,
                shown_hits: 0,
                total_files: 2,
                total_hits: 11,
                complete: false,
                offset: 70,
                cut_reasons: vec!["store_cap", "time_limit"],
                files: vec![],
                counted_only_files: 0,
                counted_only_hits: 0,
                omitted_items: 0,
            })),
            detail_limit: 200,
            error: false,
            consent_denied: false,
        })
        .unwrap();
        assert_eq!(record["coverage"], "incomplete");
        assert_eq!(record["totalHitsLowerBound"], 11);
        assert_eq!(record["totalFilesLowerBound"], 2);
        assert!(record.get("totalHits").is_none());
        assert!(record.get("totalFiles").is_none());
        validate(DisplayKind::Record, &record);
        validate(DisplayKind::Detail, &detail);
    }
}
