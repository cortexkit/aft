use super::{fields, object, registry::Build};
use aft_tools::capture::Facts;
use cortexkit_role_tool_display::{canonical_body, FieldKind, RecordSchema};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(super) fn schema() -> RecordSchema {
    let mut schema = RecordSchema::new(
        "aft/glob/1",
        1,
        BTreeMap::from([
            ("pattern".into(), FieldKind::Label),
            ("folder".into(), FieldKind::ProjectPath),
            ("shownNames".into(), FieldKind::Integer),
            ("totalNames".into(), FieldKind::Integer),
            ("totalNamesLowerBound".into(), FieldKind::Integer),
            ("coverage".into(), FieldKind::Code),
            ("cutReasons".into(), FieldKind::Code),
        ]),
    );
    fields::add_file_origin_schema(&mut schema, Some("absoluteFolder"));
    schema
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
    let record = body.as_object_mut()?;
    if let Some(pattern) = arguments["pattern"].as_str() {
        record.insert("pattern".into(), json!(pattern));
    }
    if error {
        if consent_denied {
            record.insert("reason".into(), json!("consent"));
        }
        fields::fit_record(record);
        return None;
    }
    let Some(Facts::Glob(facts)) = facts else {
        fields::fit_record(record);
        return None;
    };
    if let Some(folder) = facts
        .folder
        .as_deref()
        .and_then(|path| fields::project_relative(fields::Target::Local(path), root))
    {
        fields::set_file_path(record, ("folder", "absoluteFolder"), folder);
    }
    record.insert("shownNames".into(), json!(facts.shown));
    let (coverage, total_key) = if facts.complete {
        ("complete", "totalNames")
    } else {
        ("incomplete", "totalNamesLowerBound")
    };
    record.insert("coverage".into(), json!(coverage));
    record.insert(total_key.into(), json!(facts.admitted));
    if !facts.cut_reasons.is_empty() {
        record.insert("cutReasons".into(), json!(facts.cut_reasons));
    }
    let detail = fields::move_record_fields(
        object(json!({"names": []})),
        fields::fit_record(record),
        detail_limit,
    )?;
    fit_names(
        detail,
        facts.names,
        facts.shown,
        facts.whole_output,
        detail_limit,
    )
}

fn fit_names(
    mut detail: Map<String, Value>,
    names: Vec<(String, usize)>,
    shown: usize,
    whole_output: bool,
    limit: usize,
) -> Option<Value> {
    let bytes =
        |detail: &Map<String, Value>| canonical_body(detail).map_or(usize::MAX, |v| v.len());
    let name_bytes =
        names.iter().map(|(_, size)| size).sum::<usize>() + names.len().saturating_sub(1);
    let full_bytes = bytes(&detail).saturating_add(name_bytes);
    if names.len() == shown && full_bytes <= limit {
        detail.insert(
            "names".into(),
            Value::Array(
                names
                    .into_iter()
                    .map(|(name, _)| Value::String(name))
                    .collect(),
            ),
        );
        if whole_output && detail.get("recordOmitted").is_none() {
            aft_tools::capture::fit_whole_output(&mut detail, full_bytes, limit);
        }
        return Some(Value::Object(detail));
    }

    // Reserve room for the omission markers before keeping any names. The
    // uncollected names were counted by the renderer, not measured in bytes.
    detail.insert("truncated".into(), json!(true));
    detail.insert("omittedItems".into(), json!(shown));
    if bytes(&detail) > limit {
        if let Some(pattern) = detail.remove("pattern") {
            detail.remove("recordMoved");
            detail = fields::move_record_fields(detail, vec![("pattern", pattern)], limit)?;
        } else {
            return None;
        }
    }
    let mut available = limit.checked_sub(bytes(&detail))?;
    let kept = detail.get_mut("names")?.as_array_mut()?;
    for (name, size) in names {
        let Some(left) = available.checked_sub(size + usize::from(!kept.is_empty())) else {
            break;
        };
        available = left;
        kept.push(Value::String(name));
    }
    let omitted = shown - kept.len();
    if omitted == 0 {
        detail.remove("truncated");
        detail.remove("omittedItems");
    } else {
        detail.insert("omittedItems".into(), json!(omitted));
    }
    Some(Value::Object(detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        context::AppContext,
        protocol::{RawRequest, Response},
        run_tool_call::finish_tool_call_response,
        subc::{test_support, wire, BindTrust},
        subc_format::FormatContext,
    };
    use cortexkit_role_tool_display::{
        schema::{validate_detail, validate_record},
        validate_write, DisplayKind, DisplayWrite,
    };
    use std::path::Path;
    use subc_protocol::{Flags, Priority, PROTOCOL_VERSION};

    use super::super::super::{display, outbox};

    fn reply_bytes(req: &RawRequest, root: &Path, response: Response) -> [Vec<u8>; 2] {
        let result = finish_tool_call_response(
            "glob",
            &FormatContext::from_tool_call("glob", &req.params, root),
            response,
            false,
            None,
            None,
        );
        [false, true].map(|tool_result_body| {
            let mut outgoing = wire::build_tool_response_frame(
                PROTOCOL_VERSION,
                crate::subc::route_key(1, 1),
                1,
                Flags::new(false, Priority::Interactive, false),
                &result,
                wire::ToolResponsePolicy {
                    tool_result_body,
                    ..BindTrust::FirstParty.into()
                },
            )
            .unwrap();
            outgoing.project_tool_result().unwrap();
            outgoing.frame().body.clone()
        })
    }

    fn request(pattern: &str, path: &Path) -> RawRequest {
        RawRequest {
            id: "glob-golden".into(),
            command: "glob".into(),
            params: json!({"pattern": pattern, "path": path}),
            lsp_hints: None,
            session_id: None,
        }
    }

    #[test]
    fn glob_agent_reply_matches_golden() {
        // These are the legacy and negotiated reply bytes from before glob
        // collected record facts. Substitute only the temporary filename.
        const SUCCESS: &str = concat!(
            r#"{"content":[{"type":"text","text":"1 file matching *.rs\n\na.rs"}],"isError":false,"structuredContent":{"id":"glob-golden","success":true,"text":"1 file matching *.rs\n\na.rs","#,
            r#""rendered_files":1,"complete":true,"no_files_matched_scope":false,"skipped_foreign_mounts":0,"files":["$FILE"],"total":1,"truncated":false,"#,
            r#""index":{"trigram":{"status":"unavailable","reason":"runtime_not_observed"}},"fallback":"filesystem"}}"#,
        );
        const ERROR_HEAD: &str = r#"{"content":[{"type":"text","text":"glob: invalid pattern: error parsing glob '[': unclosed character class; missing ']'"}],"isError":true,"#;
        const ERROR_TAIL: &str = r#""structuredContent":{"id":"glob-golden","success":false,"code":"invalid_request","message":"glob: invalid pattern: error parsing glob '[': unclosed character class; missing ']'","text":"glob: invalid pattern: error parsing glob '[': unclosed character class; missing ']'"}}"#;

        let (_dir, root) = test_support::test_root("glob-record-golden");
        let root = root.as_path();
        let file = root.join("a.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let ctx = test_support::inspect_context(root);
        // The filesystem fallback returns the canonical path, including the
        // Windows `\\?\` prefix that ProjectRootId removes from the root.
        let canonical_file = file.canonicalize().unwrap();
        let success = SUCCESS.replace(
            "\"$FILE\"",
            &serde_json::to_string(&canonical_file).unwrap(),
        );
        let legacy_error = format!("{ERROR_HEAD}{ERROR_TAIL}");
        let negotiated_error = format!(r#"{ERROR_HEAD}"errorCode":"invalid_request",{ERROR_TAIL}"#);
        for (pattern, expected) in [
            ("*.rs", [&success, &success]),
            ("[", [&legacy_error, &negotiated_error]),
        ] {
            let req = request(pattern, root);
            let slot = aft_tools::capture::Slot::new(512);
            let _guard = aft_tools::capture::enter(Some(slot.clone()));
            let response = crate::commands::glob::handle_glob(&req, &ctx);
            assert_eq!(slot.take().is_some(), pattern == "*.rs");
            for (bytes, expected) in reply_bytes(&req, root, response).into_iter().zip(expected) {
                assert_eq!(String::from_utf8(bytes).unwrap(), *expected);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn glob_registered_call_publishes_handler_facts() {
        use crate::subc::{tool_provider::LedgerEdge, RouteIdentity};
        use std::sync::Arc;
        use subc_protocol::tool_call::ToolCallRequest;

        let (_dir, root) = test_support::test_root("glob-record-registration");
        let mut route: RouteIdentity = test_support::route_identity(&root, "glob-registration");
        let identity = Arc::get_mut(&mut route.0).unwrap();
        identity.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
        let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut identity.spawn_principal
        else {
            panic!("expected a bound route");
        };
        *principal_id = Some("reserved:broca".into());
        let root = root.as_path();
        std::fs::write(root.join("a.rs"), "contents").unwrap();
        let ctx = test_support::inspect_context(root);
        let req = request("*.rs", root);
        let key = LedgerEdge::key(&route, "glob-registered");
        let mut call = ToolCallRequest::new("glob", req.params.clone());
        call.call_key = Some("glob-registered".into());
        call.schema_pin = Some(display::test_record_pin("glob"));
        let mut sink =
            display::with_test_resolver(|| display::RoutedTestSink::capture(&key, &route, &call));
        {
            let _guard = display::enter(Some(&key));
            let response = crate::commands::glob::handle_glob(&req, &ctx);
            assert!(response.success, "{:?}", response.data);
            display::handler_ready(Some(&key), &response);
        }
        display::reply(&key, false, false, None);
        let record = sink.next_summary(DisplayKind::Record).await;
        assert_eq!(record["shownNames"], 1);
        assert_eq!(record["folder"], ".");
        validate_body(DisplayKind::Record, &record, root);
    }

    fn invoke(
        req: &RawRequest,
        root: &Path,
        ctx: &AppContext,
        limit: usize,
    ) -> (Response, Value, Option<Value>) {
        display::with_detail_byte_limit_for_test(limit as u64, || {
            let limit = display::detail_byte_limit() as usize;
            let slot = aft_tools::capture::Slot::new(limit);
            let _guard = aft_tools::capture::enter(Some(slot.clone()));
            let response = crate::commands::glob::handle_glob(req, ctx);
            let mut record = if response.success {
                json!({"outcome": "success", "durationMs": 0})
            } else {
                json!({"outcome": "error", "reason": response.data["code"], "durationMs": 0})
            };
            let facts = slot.take();
            if let Some(Facts::Glob(facts)) = &facts {
                let bytes = facts.names.iter().map(|(_, size)| size).sum::<usize>();
                assert!(bytes <= limit);
            }
            let entry = super::super::registry::lookup("glob").unwrap();
            let detail = (entry.build)(Build {
                body: &mut record,
                arguments: &req.params,
                root,
                facts,
                detail_limit: limit,
                error: !response.success,
                consent_denied: false,
            });
            let schema = (entry.schema)();
            schema.validate().unwrap();
            validate_record(record.as_object().unwrap(), &schema).unwrap();
            validate_body(DisplayKind::Record, &record, root);
            if let Some(detail) = &detail {
                validate_detail(detail.as_object().unwrap()).unwrap();
                validate_body(DisplayKind::Detail, detail, root);
                assert_eq!(
                    super::super::cut_detail(detail.clone(), limit),
                    Some(detail.clone())
                );
            }
            (response, record, detail)
        })
    }

    fn validate_body(kind: DisplayKind, body: &Value, root: &Path) {
        let body = body.as_object().unwrap();
        let write = DisplayWrite::new(
            subc_protocol::Principal::Direct,
            "glob-fixture",
            kind,
            display::test_record_pin("glob"),
            body.clone(),
        );
        let bytes = validate_write(&write, &outbox::ceilings()).unwrap();
        assert_eq!(bytes, canonical_body(body).unwrap());
        let encoded_root = serde_json::to_string(root).unwrap();
        assert!(!String::from_utf8(bytes)
            .unwrap()
            .contains(encoded_root.trim_matches('"')));
    }

    #[test]
    fn glob_detail_follows_grouped_render_order() {
        let (_dir, root) = test_support::test_root("glob-record-order");
        let root = root.as_path();
        let scope = root.join("scope");
        for dir in ["a", "z"] {
            std::fs::create_dir_all(scope.join(dir)).unwrap();
            for index in 0..11 {
                let file =
                    std::fs::File::create(scope.join(dir).join(format!("{index:02}.rs"))).unwrap();
                let seconds = 1_000 + index + if dir == "z" { 100 } else { 0 };
                file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
                    .unwrap();
            }
        }
        let ctx = test_support::inspect_context(root);
        let (response, record, detail) = invoke(&request("**/*.rs", &scope), root, &ctx, 4096);
        assert!(response.success, "{:?}", response.data);
        assert_eq!(
            record,
            json!({
                "outcome": "success", "durationMs": 0, "pattern": "**/*.rs", "folder": "scope",
                "shownNames": 22, "totalNames": 22, "coverage": "complete",
            })
        );
        let names: Vec<_> = ["a", "z"]
            .into_iter()
            .flat_map(|dir| {
                // A page addresses files with slashes, also on Windows.
                (0..11)
                    .rev()
                    .map(move |index| format!("scope/{dir}/{index:02}.rs"))
            })
            .collect();
        assert_eq!(detail.unwrap(), json!({"names": names}));
        let text = response.data["text"].as_str().unwrap();
        let a = Path::new("scope").join("a");
        let z = Path::new("scope").join("z");
        assert!(
            text.find(&format!("{}/ (11 files)", a.display())).unwrap()
                < text.find(&format!("{}/ (11 files)", z.display())).unwrap()
        );
        assert!(response.data["files"][0]
            .as_str()
            .unwrap()
            .ends_with(&z.join("10.rs").to_string_lossy()[..]));
    }

    #[test]
    fn glob_reduced_detail_marks_only_known_omissions_not_candidate_totals() {
        let (_dir, root) = test_support::test_root("glob-record-cut");
        let root = root.as_path();
        for index in 0..101 {
            std::fs::write(root.join(format!("file-{index:03}.txt")), "contents").unwrap();
        }
        let ctx = test_support::inspect_context(root);
        let (response, record, detail) = invoke(&request("*.txt", root), root, &ctx, 80);
        assert!(response.success, "{:?}", response.data);
        assert_eq!(response.data["candidate_count"], 101);
        assert_eq!(
            record,
            json!({
                "outcome": "success", "durationMs": 0, "pattern": "*.txt", "folder": ".",
                "shownNames": 100, "totalNamesLowerBound": 100, "coverage": "incomplete",
                "cutReasons": ["rows"],
            })
        );
        let detail = detail.unwrap();
        let names = detail["names"].as_array().unwrap();
        assert!(!names.is_empty() && names.len() < 100, "{detail}");
        assert_eq!(detail["truncated"], true);
        assert_eq!(detail["omittedItems"], 100 - names.len());
        assert!(detail.get("omittedBytes").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn glob_agent_byte_cut_retains_exact_total_but_only_rendered_names() {
        let (_dir, root) = test_support::test_root("glob-record-agent-budget");
        let root = root.as_path();
        let prefix = (0..8).fold(root.to_path_buf(), |path, _| path.join("x".repeat(110)));
        for index in 0..60 {
            let folder = prefix.join(format!("dir-{index:02}"));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("item.txt"), "contents").unwrap();
        }
        let ctx = test_support::inspect_context(root);
        let (response, record, detail) = invoke(&request("**/*.txt", root), root, &ctx, 64 * 1024);
        assert!(response.success, "{:?}", response.data);
        let shown = record["shownNames"].as_u64().unwrap() as usize;
        assert!(shown > 0 && shown < 60);
        assert_eq!(record["shownNames"], response.data["rendered_files"]);
        assert_eq!(record["totalNames"], 60);
        assert_eq!(record["coverage"], "complete");
        assert_eq!(record["cutReasons"], json!(["bytes"]));
        let detail = detail.unwrap();
        let names = detail["names"].as_array().unwrap();
        assert_eq!(names.len(), shown);
        assert!(detail.get("truncated").is_none());
        let text = response.data["text"].as_str().unwrap();
        for name in names {
            let name = name.as_str().unwrap();
            let grouped_row = format!(
                "{}/ (1 file)\n  item.txt",
                Path::new(name).parent().unwrap().display()
            );
            assert!(text.lines().any(|line| line == name) || text.contains(&grouped_row));
        }
    }

    #[test]
    fn glob_moves_kind_invalid_pattern_on_success_only() {
        let (_dir, root) = test_support::test_root("glob-record-invalid");
        let root = root.as_path();
        std::fs::write(root.join("a.rs"), "contents").unwrap();
        let ctx = test_support::inspect_context(root);
        let (response, record, detail) = invoke(&request(" *.missing", root), root, &ctx, 4096);
        assert!(response.success, "{:?}", response.data);
        assert!(record.get("pattern").is_none());
        assert_eq!(record["totalNames"], 0);
        assert_eq!(
            detail.unwrap(),
            json!({"names": [], "recordMoved": ["pattern"], "pattern": " *.missing"})
        );

        let (response, record, detail) = invoke(&request(" [", root), root, &ctx, 4096);
        assert!(!response.success, "{:?}", response.data);
        assert_eq!(
            record,
            json!({"outcome": "error", "reason": "invalid_request", "durationMs": 0})
        );
        assert!(detail.is_none());
    }
}
