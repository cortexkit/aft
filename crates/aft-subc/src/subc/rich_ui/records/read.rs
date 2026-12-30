use super::{fields, registry::Build};
use aft_tools::capture::{Facts, ReadFacts};
use cortexkit_role_tool_display::{FieldKind, RecordSchema};
use serde_json::{json, Value};

pub(super) fn schema() -> RecordSchema {
    use FieldKind::{Code, Integer, Label, ProjectPath};
    let mut schema = RecordSchema::new(
        "aft/read/1",
        1,
        [
            ("path", ProjectPath),
            ("readKind", Code),
            ("revision", Label),
            ("askedStart", Integer),
            ("askedEnd", Integer),
            ("shownStart", Integer),
            ("shownEnd", Integer),
            ("totalLines", Integer),
            ("cutReasons", Code),
            ("widthPx", Integer),
            ("heightPx", Integer),
            ("shownWidthPx", Integer),
            ("shownHeightPx", Integer),
            ("imageFormat", Code),
            ("offset", Integer),
            ("shownEntries", Integer),
            ("totalEntries", Integer),
            ("totalEntriesLowerBound", Integer),
            ("repository", Label),
            ("number", Integer),
            ("commentCount", Integer),
        ]
        .into_iter()
        .map(|(key, kind)| (key.to_owned(), kind))
        .collect(),
    );
    fields::add_file_origin_schema(&mut schema, Some("absolutePath"));
    schema
}

pub(super) fn build(input: Build<'_>) -> Option<Value> {
    if input.consent_denied {
        input.body["reason"] = json!("consent");
        return None;
    }
    let Some(Facts::Read(facts)) = input.facts else {
        return None;
    };
    let target = ["filePath", "path", "file"]
        .into_iter()
        .find_map(|key| input.arguments[key].as_str());
    let revision = input.arguments["ref"]
        .as_str()
        .filter(|value| !value.trim().is_empty());
    if target.is_none_or(|value| {
        matches!(
            fields::classify_target(value, false),
            fields::Target::Local(_)
        )
    }) {
        if let Some(path) = facts
            .path
            .as_deref()
            .and_then(|path| fields::project_relative(fields::Target::Local(path), input.root))
            .filter(|path| revision.is_none() || !std::path::Path::new(path).is_absolute())
        {
            fields::set_file_path(input.body.as_object_mut()?, ("path", "absolutePath"), path);
        }
    }
    if let Some(revision) = revision.and_then(fields::label) {
        input.body["revision"] = json!(revision);
    }
    if input.error {
        return None;
    }
    input.body.as_object_mut().unwrap().extend(facts.fields);
    let detail = facts.detail?;
    if let Some(invalid) = revision.filter(|value| fields::label(value).is_none()) {
        ReadFacts::detail_with_revision(detail, invalid, input.detail_limit)
    } else {
        Some(detail)
    }
}

#[cfg(test)]
mod tests {
    use crate::subc::{self, RouteIdentity, ToolCallResult};
    use serde_json::{json, Value};
    use std::{path::Path, sync::Arc};

    fn setup(test: &str) -> (tempfile::TempDir, RouteIdentity) {
        let (dir, root) = subc::test_support::test_root(test);
        let mut route = subc::test_support::route_identity(&root, test);
        let data = Arc::get_mut(&mut route.0).unwrap();
        data.role = subc::tool_provider::RouteRole::ToolProviderV1;
        let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut data.spawn_principal
        else {
            panic!("expected a bound route");
        };
        *principal_id = Some("reserved:basal".into());
        data.call_mode = subc_protocol::call_mode::CallMode::Codemode;
        (dir, route)
    }

    fn request(params: Value) -> crate::protocol::RawRequest {
        crate::protocol::RawRequest {
            id: "read-fixture".into(),
            command: "read".into(),
            params,
            lsp_hints: None,
            session_id: None,
        }
    }

    fn write_picture(path: &Path, width: u32, height: u32) {
        image::RgbImage::from_pixel(width, height, image::Rgb([17, 47, 71]))
            .save(path)
            .unwrap();
    }

    fn encoded(result: &ToolCallResult, route: &RouteIdentity) -> Vec<u8> {
        let mut outgoing = subc::wire::build_tool_response_frame(
            subc::PROTOCOL_VERSION,
            subc::route_key(7, 3),
            42,
            subc::control_flags(),
            result,
            route,
        )
        .unwrap();
        outgoing.project_tool_result().unwrap();
        outgoing.frame.body
    }

    #[test]
    fn read_reply_matches_pre_capture_wire_goldens() {
        let (dir, mut route) = setup("read-reply-golden");
        let ctx = subc::test_support::inspect_context(dir.path());
        std::fs::write(dir.path().join("short.txt"), "zero\nquoted \"é\"\nlast\n").unwrap();
        write_picture(&dir.path().join("pixel.png"), 2, 1);
        for (params, ranged, goldens) in [
            (
                json!({"file":"short.txt", "start_line":2, "end_line":2}),
                true,
                ["6e218e61ac071ccba207a26ab9cde20bf2d0d3c2933c82eb2830ac6953bc69cc"; 2],
            ),
            (
                json!({"file":"short.txt", "start_line":3, "end_line":2}),
                true,
                [
                    "b4223152942be1795984a436379748a404603d5ddfc5f995480c862a5e993f77",
                    "eae5540e972a3cf42524a372bebfa12de7bcbb8f3712d85cc1ee1e59de9d3c26",
                ],
            ),
            (
                json!({"file":"pixel.png"}),
                false,
                [
                    "bfdf33252b13ec215e40d0fcc4d5fd170ca3cee56ccd42821c23dcc1813867d8",
                    "3f6afe06ab608caf9ea20ae9822d73d1cc1d5bf1aee0ef59ef00a2844cef98d8",
                ],
            ),
        ] {
            let slot = aft_tools::capture::Slot::new(2048);
            let _guard = aft_tools::capture::enter(Some(slot.clone()));
            let response = crate::commands::read::handle_read(&request(params.clone()), &ctx);
            assert!(matches!(
                slot.take(),
                Some(aft_tools::capture::Facts::Read(_))
            ));
            let text = aft_tools::subc_format::format_response("read", &response, ranged);
            let result = ToolCallResult { text, response };
            // These digests cover the whole encoded body, not a reconstruction
            // from parsed JSON, for both legacy and negotiated replies.
            for (negotiated, golden) in [false, true].into_iter().zip(goldens) {
                Arc::get_mut(&mut route.0).unwrap().tool_result_body = negotiated;
                let bytes = encoded(&result, &route);
                assert_eq!(
                    blake3::hash(&bytes).to_hex().as_str(),
                    golden,
                    "{params}; negotiated={negotiated}"
                );
            }
        }
    }

    #[cfg(unix)]
    mod records {
        use super::*;
        use crate::subc::rich_ui::display;
        use cortexkit_role_tool_display::{
            canonical_body,
            schema::{validate_detail, validate_record},
            validate_write, DisplayKind, DisplayWrite,
        };
        use subc_protocol::tool_call::{CallOrigin, ToolCallRequest};

        async fn read(
            ctx: &crate::context::AppContext,
            route: &RouteIdentity,
            call_key: &str,
            params: Value,
            limit: usize,
        ) -> (Value, Value, Value) {
            let args = json!({"filePath":params["file"], "ref":params["ref"]});
            let mut call = ToolCallRequest::new("read", args);
            call.call_key = Some(call_key.into());
            let principal = subc_protocol::Principal::Reserved {
                module_id: "thalamus-harness".into(),
            };
            let pin = display::test_record_pin("read");
            call.origin = Some(
                CallOrigin::new(principal.clone(), call_key.to_owned())
                    .with_schema_pin(pin.clone()),
            );
            let key = subc::tool_provider::LedgerEdge::key(route, call_key);
            let mut sink = display::with_detail_byte_limit_for_test(limit as u64, || {
                display::with_test_resolver(|| display::RoutedTestSink::capture(&key, route, &call))
            });
            let guard = display::enter(Some(&key));
            let reply = crate::commands::read::handle_read(&request(params), ctx);
            assert!(reply.success, "{}", reply.data);
            display::handler_ready(Some(&key), &reply);
            drop(guard);
            display::reply(&key, false, false, None);

            let record = sink.next_write(DisplayKind::Record).await;
            let detail = sink.next_write(DisplayKind::Detail).await;
            sink.assert_empty();
            validate_record(record.as_object().unwrap(), &super::super::schema()).unwrap();
            validate_detail(detail.as_object().unwrap()).unwrap();
            for (kind, body) in [
                (DisplayKind::Record, &record),
                (DisplayKind::Detail, &detail),
            ] {
                let body = body.as_object().unwrap();
                let write =
                    DisplayWrite::new(principal.clone(), call_key, kind, &pin, body.clone());
                assert_eq!(
                    validate_write(&write, &crate::subc::rich_ui::outbox::ceilings()).unwrap(),
                    canonical_body(body).unwrap()
                );
                assert!(!serde_json::to_string(body).unwrap().contains(
                    ctx.config()
                        .project_root
                        .as_deref()
                        .unwrap()
                        .to_str()
                        .unwrap()
                ));
            }
            display::with_detail_byte_limit_for_test(limit as u64, || {
                let limit = display::detail_byte_limit() as usize;
                assert_eq!(
                    crate::subc::rich_ui::records::cut_detail(detail.clone(), limit),
                    Some(detail.clone())
                );
            });
            (record, detail, reply.data)
        }

        fn enable_hashline(ctx: &crate::context::AppContext, path: &Path) {
            assert!(
                ctx.hashline_bindings()
                    .register(
                        path,
                        crate::protocol::DEFAULT_SESSION_ID,
                        crate::hashline::integration::RegistrationRequest {
                            configured_enabled: true,
                            edit_slot_survives: true,
                            read_slot_survives: true,
                        }
                    )
                    .effective
            );
        }

        #[tokio::test]
        async fn requested_text_window_agrees_on_plain_and_tagged_reads() {
            let (_dir, route) = setup("read-record-range");
            // Use the route's project identity: macOS temporary paths can
            // enter the same directory through an alias such as /var.
            let file = route.project_root.join("range.txt");
            let text: String = (1..=2000).map(|line| format!("line {line}\n")).collect();
            std::fs::write(&file, text).unwrap();
            let ctx = subc::test_support::inspect_context(&route.project_root);
            let expected: Vec<_> = (120..=245)
                .map(|line| json!({"line":line,"text":format!("line {line}")}))
                .collect();
            for (key, path, total) in [
                ("streamed", json!("range.txt"), None),
                ("tagged", json!("range.txt"), Some(json!(2000))),
                ("absolute", json!(file), Some(json!(2000))),
            ] {
                if key == "tagged" {
                    enable_hashline(&ctx, &route.project_root);
                }
                let (record, detail, reply) = read(
                    &ctx,
                    &route,
                    key,
                    json!({"file":path,"start_line":120,"end_line":245}),
                    8192,
                )
                .await;
                assert_eq!(record["readKind"], "text");
                assert_eq!(record["path"], "range.txt");
                assert_eq!(record["askedStart"], 120);
                assert_eq!(record["askedEnd"], 245);
                assert_eq!(record["shownStart"], 120);
                assert_eq!(record["shownEnd"], 245);
                assert_eq!(record.get("totalLines"), total.as_ref());
                assert!(record.get("cutReasons").is_none());
                assert_eq!(detail, json!({"lines":expected}));
                assert_eq!(reply["lines_read"], 126);
            }
            let (record, detail, _) = read(
                &ctx,
                &route,
                "small-detail",
                json!({"file":"range.txt","start_line":120,"end_line":245}),
                128,
            )
            .await;
            assert!(record.get("cutReasons").is_none());
            let retained = detail["lines"].as_array().unwrap();
            assert!(!retained.is_empty() && retained.len() < expected.len());
            assert_eq!(retained, &expected[..retained.len()]);
            assert_eq!(detail["truncated"], true);
            assert_eq!(detail["omittedItems"], expected.len() - retained.len());
            assert!(detail.get("omittedBytes").is_none());
        }

        #[tokio::test]
        async fn elided_read_keeps_rendered_lines_and_the_elided_run() {
            let (dir, route) = setup("read-record-elided");
            let ctx = subc::test_support::inspect_context(dir.path());
            enable_hashline(&ctx, dir.path());
            let line = "x".repeat(1800);
            let mut text = format!("{line}\n").repeat(60);
            text.push_str("suffix\n");
            std::fs::write(dir.path().join("gap.txt"), text).unwrap();
            let (record, detail, reply) =
                read(&ctx, &route, "elided", json!({"file":"gap.txt"}), 200_000).await;
            assert_eq!(record["cutReasons"], json!(["bytes", "elided"]));
            assert_eq!(record["shownEnd"], 61);
            let entries = detail["lines"].as_array().unwrap();
            let (elision, lines) = entries.split_last().unwrap();
            let (suffix, prefix) = lines.split_last().unwrap();
            assert!(!prefix.is_empty());
            assert_eq!(suffix, &json!({"line":61,"text":"suffix"}));
            assert_eq!(
                elision,
                &json!({"elidedFrom":prefix.len() + 1, "elidedTo":60})
            );
            assert_eq!(reply["lines_read"], lines.len());
            for (index, row) in prefix.iter().enumerate() {
                assert_eq!(row, &json!({"line":index+1,"text":line}));
            }
        }

        #[tokio::test]
        async fn folder_and_picture_keep_only_display_metadata() {
            let (dir, route) = setup("read-record-media");
            let ctx = subc::test_support::inspect_context(dir.path());
            let folder = dir.path().join("folder");
            std::fs::create_dir(&folder).unwrap();
            for name in ["a", "b", "c", "d"] {
                std::fs::write(folder.join(name), "").unwrap();
            }
            let (record, detail, reply) = read(
                &ctx,
                &route,
                "folder",
                json!({"file":"folder","start_line":2,"end_line":3}),
                1024,
            )
            .await;
            assert_eq!(record["readKind"], "folder");
            assert_eq!(record["offset"], 1);
            assert_eq!(record["shownEntries"], 2);
            assert_eq!(record["totalEntries"], 4);
            assert!(record.get("totalEntriesLowerBound").is_none());
            assert_eq!(reply["entries"].as_array().unwrap().len(), 3);
            assert_eq!(detail, json!({"entries":["b","c"]}));

            write_picture(&dir.path().join("large.png"), 2048, 8);
            let (record, detail, reply) =
                read(&ctx, &route, "picture", json!({"file":"large.png"}), 1024).await;
            assert_eq!(record["readKind"], "picture");
            assert_eq!(
                detail,
                json!({"widthPx":2048,"heightPx":8,"shownWidthPx":1024,"shownHeightPx":4,"imageFormat":"png"})
            );
            for (key, value) in detail.as_object().unwrap() {
                assert_eq!(&record[key], value);
            }
            assert!(reply["attachments"][0]["data"].is_string());
        }

        #[tokio::test]
        async fn ranged_revision_records_the_requested_path_not_the_staged_blob() {
            let (dir, route) = setup("read-record-revision");
            let ctx = subc::test_support::inspect_context(&route.project_root);
            ctx.update_config(|config| config.revision_reads = true);
            let git = |args: &[&str]| {
                let result = crate::git_test_support::git_command()
                    .current_dir(dir.path())
                    .args(args)
                    .output()
                    .unwrap();
                assert!(result.status.success(), "git {args:?}: {result:?}");
            };
            git(&["init"]);
            let file = dir.path().join("version.txt");
            std::fs::write(&file, "base\noriginal\nthird\n").unwrap();
            git(&["add", "version.txt"]);
            git(&[
                "-c",
                "user.name=AFT",
                "-c",
                "user.email=aft@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "fixture",
            ]);
            std::fs::write(&file, "base\nmodified\nthird\n").unwrap();
            let (record, detail, _) = read(
                &ctx,
                &route,
                "revision",
                json!({"file":"version.txt","ref":"HEAD","start_line":2,"end_line":2}),
                1024,
            )
            .await;
            assert_eq!(record["readKind"], "text");
            assert_eq!(record["revision"], "HEAD");
            assert_eq!(record["path"], "version.txt");
            assert_eq!(record["shownStart"], 2);
            assert_eq!(record["shownEnd"], 2);
            assert_eq!(detail, json!({"lines":[{"line":2,"text":"original"}]}));
        }
    }
}
