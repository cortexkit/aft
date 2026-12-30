use super::{fields, registry::Build};
use aft_tools::capture::Facts;
use cortexkit_role_tool_display::{FieldKind, RecordSchema};
use serde_json::{json, Value};

pub(super) fn schema() -> RecordSchema {
    let mut schema = RecordSchema::new(
        "aft/outline/1",
        1,
        [
            ("path".into(), FieldKind::ProjectPath),
            ("targetCount".into(), FieldKind::Integer),
            ("symbolCount".into(), FieldKind::Integer),
            ("fileCount".into(), FieldKind::Integer),
            ("folder".into(), FieldKind::Boolean),
            ("coverage".into(), FieldKind::Code),
            ("cutReasons".into(), FieldKind::Code),
        ]
        .into(),
    );
    fields::add_file_origin_schema(&mut schema, Some("absolutePath"));
    schema
}

pub(super) fn build(mut input: Build<'_>) -> Option<Value> {
    let Some(Facts::Outline(facts)) = input.facts.take() else {
        return input.stub();
    };
    if let Some(path) = facts
        .project_path
        .as_deref()
        .and_then(|path| fields::project_relative(fields::classify_target(path, false), input.root))
    {
        fields::set_file_path(input.body.as_object_mut()?, ("path", "absolutePath"), path);
    }
    if facts.target_count != 0 || !input.error {
        input.body["targetCount"] = json!(facts.target_count);
    }
    if input.error {
        if input.consent_denied {
            input.body["reason"] = json!("consent");
        }
        return None;
    }
    input.body["coverage"] = json!(if facts.complete {
        "complete"
    } else {
        "incomplete"
    });
    input.body["symbolCount"] = json!(facts.symbol_count);
    input.body["fileCount"] = json!(facts.file_count);
    if facts.folder {
        input.body["folder"] = json!(true);
    }
    if !facts.cut_reasons.is_empty() {
        input.body["cutReasons"] = json!(facts.cut_reasons);
    }
    facts.detail
}

#[cfg(test)]
mod tests {
    use super::schema;
    use std::{fs, path::Path, sync::Arc, time::SystemTime};

    use crate::{
        context::AppContext,
        protocol::RawRequest,
        run_tool_call::ToolCallResult,
        subc::{self, rich_ui::display, test_support, wire, RouteIdentity},
    };
    use cortexkit_role_tool_display::{
        canonical_body,
        schema::{validate_detail, validate_record},
        validate_write, DisplayKind, DisplayWrite,
    };
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use subc_protocol::tool_call::ToolCallRequest;

    const URL: &str = "http://127.0.0.1:9/page.md";
    #[cfg(not(windows))]
    const REFUSED: &str = "/aft-outline-do-not-exist.rs";
    #[cfg(windows)]
    const REFUSED: &str = "C:/aft-outline-do-not-exist.rs";
    type Publications = Vec<(DisplayKind, Value)>;

    struct Fixture {
        _dir: tempfile::TempDir,
        route: RouteIdentity,
        ctx: Arc<AppContext>,
    }

    impl Fixture {
        fn new() -> Self {
            let (dir, root) = test_support::test_root("display-outline");
            let mut route = test_support::route_identity(&root, "display-outline");
            let data = Arc::get_mut(&mut route.0).unwrap();
            data.role = subc::tool_provider::RouteRole::ToolProviderV1;
            let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
                &mut data.spawn_principal
            else {
                panic!("expected a bound route");
            };
            *principal_id = Some("reserved:broca".into());
            let ctx = test_support::inspect_context(root.as_path());
            ctx.update_config(|config| {
                config.storage_dir = Some(root.as_path().join("storage"));
                config.url_fetch_allow_private = true;
            });
            fs::create_dir(root.as_path().join("src")).unwrap();
            fs::write(root.as_path().join("src/alpha.rs"), "fn alpha() {}\n").unwrap();
            fs::write(root.as_path().join("src/beta.rs"), "\nfn beta() {}\n").unwrap();
            fs::write(root.as_path().join("src/notes.txt"), "notes\n").unwrap();
            let source = "# Introduction\n\nSome text.\n";
            let cache = ctx.cache_dir();
            let path = crate::url_fetch::cache_content_path_for_url(&cache, URL, ".md");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
            fs::write(
                crate::url_fetch::cache_meta_path_for_url(&cache, URL),
                serde_json::to_vec(&json!({
                    "format_version": 1,
                    "url": URL,
                    "contentType": "text/markdown",
                    "extension": ".md",
                    "fetchedAt": SystemTime::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64,
                    "download_truncated": false,
                    "downloaded_bytes": source.len(),
                    "total_bytes": source.len(),
                }))
                .unwrap(),
            )
            .unwrap();
            Self {
                _dir: dir,
                route,
                ctx,
            }
        }

        fn root(&self) -> &Path {
            &self.route.project_root
        }

        fn call(
            &self,
            tool: &str,
            key: &str,
            arguments: Value,
            capture: bool,
        ) -> (ToolCallResult, Publications) {
            let mut call = ToolCallRequest::new(tool, arguments);
            let pin = display::test_record_pin(tool);
            call.call_key = Some(key.into());
            call.schema_pin = Some(pin.clone());
            let ledger_key = subc::tool_provider::LedgerEdge::key(&self.route, key);
            let (result, observed) = display::ActiveCall::observe_publications(key, || {
                if capture {
                    display::with_test_resolver(|| {
                        display::register(&ledger_key, &self.route, &call)
                    });
                }
                let translated = aft_tools::subc_translate::subc_translate(
                    "outline",
                    &call.arguments,
                    self.root(),
                )
                .unwrap();
                let request = RawRequest {
                    id: "outline-golden".into(),
                    command: translated.command,
                    params: Value::Object(translated.args),
                    lsp_hints: None,
                    session_id: None,
                };
                let _guard = display::enter(Some(&ledger_key));
                let response = crate::commands::outline::handle_outline(&request, &self.ctx);
                display::handler_ready(Some(&ledger_key), &response);
                display::reply(
                    &ledger_key,
                    false,
                    !response.success,
                    response.data["code"].as_str(),
                );
                let text = crate::subc_format::format_response("outline", &response, false);
                ToolCallResult { text, response }
            });
            let observed = observed
                .into_iter()
                .map(|item| {
                    assert_eq!(item.call_key, key);
                    assert_eq!(item.schema_pin, pin);
                    (item.kind, item.body)
                })
                .collect();
            (result, observed)
        }
    }

    fn reply_bytes(result: &ToolCallResult, negotiated: bool) -> Vec<u8> {
        let mut frame = wire::build_tool_response_frame(
            subc_protocol::PROTOCOL_VERSION,
            subc::route_key(1, 1),
            1,
            subc::control_flags(),
            result,
            wire::ToolResponsePolicy {
                output_scope: None,
                trust: subc::BindTrust::FirstParty,
                tool_result_body: negotiated,
                model_only: false,
                codemode: false,
                harness_display: None,
            },
        )
        .unwrap();
        frame.project_tool_result().unwrap();
        frame.frame.body.to_vec()
    }

    fn validate(fixture: &Fixture, tool: &str, key: &str, writes: &[(DisplayKind, Value)]) {
        let pin = display::test_record_pin(tool);
        for (kind, body) in writes {
            let map = body.as_object().unwrap();
            match kind {
                DisplayKind::Record => validate_record(map, &schema()).unwrap(),
                DisplayKind::Detail => validate_detail(map).unwrap(),
                _ => panic!("unexpected publication {kind:?}"),
            }
            let write = DisplayWrite::new(
                subc_protocol::Principal::Reserved {
                    module_id: "broca".into(),
                },
                key,
                kind.clone(),
                &pin,
                map.clone(),
            );
            let canonical = canonical_body(map).unwrap();
            assert_eq!(
                validate_write(&write, &super::super::super::outbox::ceilings()).unwrap(),
                canonical
            );
            assert!(!String::from_utf8(canonical)
                .unwrap()
                .contains(fixture.root().file_name().unwrap().to_str().unwrap()));
        }
    }

    fn one_file(path: &str, name: &str, line: usize) -> Value {
        json!({"path":path,"status":"shown","symbols":[{"kind":"function","name":name,"line":line,"startLine":line,"endLine":line}]})
    }

    fn target(path: &str, mode: &str, status: &str, files: Vec<Value>) -> Value {
        json!({"target":path,"status":status,"requested":{"mode":mode},"files":files})
    }

    #[test]
    fn registered_outline_records_the_rendered_page_and_aliases() {
        let fixture = Fixture::new();
        assert_eq!(
            (super::super::registry::lookup("aft_outline")
                .unwrap()
                .schema)(),
            (super::super::registry::lookup("outline").unwrap().schema)(),
        );
        let alpha = one_file("src/alpha.rs", "alpha", 1);
        let beta = one_file("src/beta.rs", "beta", 2);
        for (name, args, path, coverage, targets) in [
            (
                "file",
                json!({"target":"src/alpha.rs"}),
                Some("src/alpha.rs"),
                "complete",
                vec![target(
                    "src/alpha.rs",
                    "structure",
                    "shown",
                    vec![alpha.clone()],
                )],
            ),
            (
                "folder",
                json!({"target":"src"}),
                Some("src"),
                "incomplete",
                vec![target(
                    "src",
                    "structure",
                    "partial",
                    vec![
                        alpha.clone(),
                        beta.clone(),
                        json!({"path":"src/notes.txt","status":"skipped","symbols":[]}),
                    ],
                )],
            ),
            (
                "array",
                json!({"target":["src/beta.rs","src/alpha.rs","src/beta.rs"]}),
                None,
                "complete",
                vec![
                    target("src/beta.rs", "structure", "shown", vec![beta.clone()]),
                    target("src/alpha.rs", "structure", "shown", vec![alpha.clone()]),
                    target("src/beta.rs", "structure", "shown", vec![beta.clone()]),
                ],
            ),
            (
                "files",
                json!({"target":"src","files":true}),
                Some("src"),
                "complete",
                vec![target(
                    "src",
                    "files",
                    "shown",
                    ["src/alpha.rs", "src/beta.rs", "src/notes.txt"]
                        .into_iter()
                        .map(|path| json!({"path":path,"status":"shown","symbols":[]}))
                        .collect(),
                )],
            ),
            (
                "url",
                json!({"target":URL}),
                None,
                "complete",
                vec![target(
                    URL,
                    "structure",
                    "shown",
                    vec![
                        json!({"path":URL,"status":"shown","symbols":[{"kind":"heading","name":"Introduction","line":1,"startLine":1,"endLine":3}]}),
                    ],
                )],
            ),
        ] {
            let mut first = None;
            for tool in ["aft_outline", "outline"] {
                let key = format!("{name}-{tool}");
                let (result, mut writes) = fixture.call(tool, &key, args.clone(), true);
                assert!(result.response.success, "{name}: {:?}", result.response);
                assert_eq!(writes.len(), 2, "{name}: {writes:?}");
                assert_eq!(writes[0].0, DisplayKind::Record);
                assert_eq!(writes[1].0, DisplayKind::Detail);
                validate(&fixture, tool, &key, &writes);
                let record = &mut writes[0].1;
                assert_eq!(record["outcome"], "success");
                assert_eq!(record["coverage"], coverage);
                assert_eq!(record["targetCount"], targets.len());
                assert_eq!(record.get("path").and_then(Value::as_str), path);
                assert!(record.get("cutReasons").is_none());
                match name {
                    "file" => {
                        assert_eq!(record["symbolCount"], 1);
                        assert_eq!(record["fileCount"], 1);
                        assert!(record.get("folder").is_none());
                    }
                    "folder" => assert_eq!(record["folder"], true),
                    _ => {}
                }
                for timing in ["durationMs", "queuedMs", "heldMs"] {
                    record.as_object_mut().unwrap().remove(timing);
                }
                let mut detail = writes[1].1.clone();
                for target in detail["targets"].as_array_mut().unwrap() {
                    for file in target["files"].as_array_mut().unwrap() {
                        for symbol in file["symbols"].as_array_mut().unwrap() {
                            let label = symbol.as_object_mut().unwrap().remove("label").unwrap();
                            let label = label.as_str().unwrap();
                            if name == "file" {
                                assert_eq!(label, "  fn alpha() {}");
                            } else {
                                assert!(
                                    label.contains(symbol["name"].as_str().unwrap()),
                                    "{name}: {label}"
                                );
                            }
                        }
                    }
                }
                assert_eq!(detail["targets"], json!(targets), "{name}");
                if let Some(first) = &first {
                    assert_eq!(&writes, first, "{name}");
                } else {
                    first = Some(writes);
                }
            }
        }
    }

    #[test]
    fn refused_absolute_outline_emits_only_a_valid_error_record() {
        let fixture = Fixture::new();
        let (result, writes) = fixture.call(
            "aft_outline",
            "absolute-refusal",
            json!({"target":REFUSED}),
            true,
        );
        assert!(!result.response.success, "{:?}", result.response);
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(writes[0].0, DisplayKind::Record);
        validate(&fixture, "aft_outline", "absolute-refusal", &writes);
        let body = &writes[0].1;
        assert_eq!(body["outcome"], "error");
        assert_eq!(body["targetCount"], 1);
        assert!(body.get("path").is_none());
        assert!(body.get("coverage").is_none());
        assert!(!body.to_string().contains("aft-outline-do-not-exist"));
        let handler_message = result.response.data["message"].as_str().unwrap();
        assert!(!body.to_string().contains(handler_message));
    }

    #[test]
    fn outline_cuts_display_symbols_without_cutting_the_agent_page() {
        let fixture = Fixture::new();
        let source: String = (0..100)
            .map(|i| format!("fn entry_{i:03}() {{}}\n"))
            .collect();
        fs::write(fixture.root().join("src/many.rs"), source).unwrap();
        let limit = 430;
        let (_, writes) = display::with_detail_byte_limit_for_test(limit, || {
            fixture.call(
                "outline",
                "small-detail",
                json!({"target":"src/many.rs"}),
                true,
            )
        });
        assert_eq!(writes.len(), 2);
        validate(&fixture, "outline", "small-detail", &writes);
        assert_eq!(writes[0].1["coverage"], "complete");
        // The record counts every symbol even though the detail keeps fewer.
        assert_eq!(writes[0].1["symbolCount"], 100);
        assert_eq!(writes[0].1["fileCount"], 1);
        assert!(writes[0].1.get("cutReasons").is_none());
        let detail = &writes[1].1;
        assert_eq!(detail["truncated"], true);
        assert!(detail.get("omittedBytes").is_none());
        let symbols = detail["targets"][0]["files"][0]["symbols"]
            .as_array()
            .unwrap();
        assert!(!symbols.is_empty() && symbols.len() < 100);
        assert_eq!(symbols[0]["name"], "entry_000");
        assert_eq!(
            super::super::cut_detail(detail.clone(), limit as usize).as_ref(),
            Some(detail)
        );
    }

    #[test]
    fn outline_reply_golden() {
        let fixture = Fixture::new();
        // These digests were taken with outline capture disabled. Substitute only
        // the randomly allocated fixture root in the stored wire bytes.
        for (case, input, golden) in [
            (
                "file",
                json!({"target":"src/alpha.rs"}),
                Some("8f1b66a83e7785d319bc2e0ee111d26316fea8232e968677a2df3b75d36f98f0"),
            ),
            (
                "folder",
                json!({"target":"src"}),
                Some("57069263f67eeb4a1976e0e0c1a5d9918d4c82cf89e1efc1cd6c3f942ec33c03"),
            ),
            (
                "array",
                json!({"target":["src/beta.rs","src/alpha.rs"]}),
                Some("398c018e6a8b01a253b94670970272da8690ee23b05a48c6af674191c89aadce"),
            ),
            (
                "files",
                json!({"target":"src","files":true}),
                Some("24eae481c976b91941727b644f48f2a41fe3040f84559130b853b9433772c81a"),
            ),
            ("url", json!({"target":URL}), None),
            ("error", json!({"target":REFUSED}), None),
        ] {
            let (baseline, writes) = fixture.call("outline", case, input.clone(), false);
            assert!(writes.is_empty());
            let (result, writes) = fixture.call("outline", case, input, true);
            assert_eq!(writes.len(), if case == "error" { 1 } else { 2 });
            assert_eq!(
                result.response.success,
                case != "error",
                "{:?}",
                result.response
            );
            for negotiated in [false, true] {
                let bytes = reply_bytes(&result, negotiated);
                assert_eq!(
                    bytes,
                    reply_bytes(&baseline, negotiated),
                    "{case} ({negotiated})"
                );
                if let Some(golden) = golden.filter(|_| cfg!(unix)) {
                    let root = serde_json::to_string(fixture.root()).unwrap();
                    let normalized = String::from_utf8(bytes)
                        .unwrap()
                        .replace(&root[1..root.len() - 1], "<root>");
                    assert_eq!(
                        format!("{:x}", Sha256::digest(&normalized)),
                        golden,
                        "{case}: {normalized}"
                    );
                }
            }
        }
    }
}
