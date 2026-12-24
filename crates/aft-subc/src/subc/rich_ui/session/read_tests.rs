use super::*;

const SOURCE: &str =
    "pub fn session_marker() -> u32 { session_leaf() }\npub fn session_leaf() -> u32 { 42 }\n";

pub(super) fn dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    assert!(matches!(
        crate::sandbox_spawn::current_authenticated_principal(),
        AuthenticatedPrincipal::RouteBind {
            trust: PrincipalTrust::Untrusted,
            route_channel: 41,
            route_epoch: 9,
            ..
        }
    ));
    match request.command.as_str() {
        "read" => crate::commands::read::handle_read(&request, ctx),
        "outline" => crate::commands::outline::handle_outline(&request, ctx),
        "zoom" => crate::commands::zoom::handle_zoom(&request, ctx),
        "semantic_search" => {
            crate::commands::semantic_search::handle_semantic_search(&request, ctx)
        }
        "grep" => crate::commands::grep::handle_grep(&request, ctx),
        "glob" => crate::commands::glob::handle_glob(&request, ctx),
        "callers" => crate::commands::callers::handle_callers(&request, ctx),
        other => panic!("unexpected session-read command: {other}"),
    }
}

pub(super) async fn query_with(
    f: &Fixture,
    name: &str,
    args: Value,
    dispatch: DispatchFn,
) -> Value {
    let mut args = args;
    args["rich_ui_op"] = json!(format!("{name}@1"));
    let operation = super::super::super::admission::prepare(name, &args).unwrap();
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(f.carrier.root.clone(), f.ctx.clone()));
    let routes = HashMap::from([
        (route_key(41, 9), f.carrier.clone()),
        (route_key(43, 9), f.policy.clone()),
    ]);
    let reply = tool_provider::route_tests::exchange_decoded_with_capabilities(
        decoded_request(name, args, "reader", None, 71),
        &routes,
        &executor,
        &Arc::new(DispatchPathMetrics::new()),
        dispatch,
        PROOFS,
    )
    .await;
    assert_eq!(reply.frame.header.ty, FrameType::Response);
    let body: Value = serde_json::from_slice(&reply.frame.body).unwrap();
    super::super::super::carrier::validate_body(Some(&operation.entry), &body).unwrap();
    body
}

pub(super) fn indexed_fixture(shape: &str) -> Fixture {
    indexed_fixture_with_setup(shape, |_| {})
}

pub(super) fn indexed_fixture_with_setup(shape: &str, setup: impl FnOnce(&mut Fixture)) -> Fixture {
    let mut f = Fixture::new(if shape == "worker" { "worker" } else { "head" });
    setup(&mut f);
    std::fs::write(f.policy.project_root.join("main.rs"), SOURCE).unwrap();
    let request: RawRequest = serde_json::from_value(json!({
        "id":"configure-session-reads", "command":"configure", "harness":"runner",
        "project_root":f.policy.project_root, "storage_dir":f.dir.path().join("storage"),
        "config":[{"tier":"user", "source":f.dir.path().join("aft.jsonc"),
            "doc":json!({"indexes":{"trigram":true,"semantic":false,"callgraph":true}}).to_string()}]
    }))
    .unwrap();
    let response = crate::commands::configure::handle_configure(&request, &f.ctx);
    assert!(response.success, "configure: {response:?}");
    crate::runtime_drain::drain_deferred_configure_maintenance(&f.ctx);
    // The index store serves search and the call graph once its build ends.
    aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&f.ctx);
    if shape == "non-core-head" {
        for route in [&mut f.carrier, &mut f.policy] {
            Arc::get_mut(&mut route.0)
                .unwrap()
                .scope
                .as_mut()
                .unwrap()
                .owner =
                serde_json::from_value(json!({"kind":"reserved", "module_id":"thalamus"})).unwrap();
        }
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut Arc::get_mut(&mut f.policy.0).unwrap().spawn_principal
        {
            *principal_id = Some("reserved:thalamus".into());
        }
    } else if shape == "flow-head" {
        for route in [&mut f.carrier, &mut f.policy] {
            Arc::get_mut(&mut route.0)
                .unwrap()
                .scope
                .as_mut()
                .unwrap()
                .attributes
                .flow_id = Some("flow".into());
        }
    }
    if shape == "worker" {
        f.record(&f.policy, "worker");
    }
    access_grants::register(&f.policy, &f.ctx).unwrap();
    f
}

#[tokio::test]
async fn session_read_carrier_does_not_count_as_an_agent_repeat() {
    use crate::response_finalize::repeat_breaker::RepeatCall;
    use std::time::{Duration, Instant};

    let _manifest =
        super::super::super::authorization::set_test_manifest_for_test(Some(MANIFEST.to_vec()));
    let f = indexed_fixture("head");
    let args = json!({"path":"main.rs"});
    for _ in 0..3 {
        let body = query_with(&f, "read", args.clone(), dispatch).await;
        assert_eq!(body["isError"], false, "{body}");
    }

    let first = Instant::now() + Duration::from_secs(30);
    let call = RepeatCall::new("read", &args);
    let observe = |seconds| {
        f.ctx.repeat_breaker().observe_at(
            &f.policy.session,
            &call,
            0,
            first + Duration::from_secs(seconds),
        )
    };
    assert!(observe(0).is_none(), "the agent has only read once");
    assert!(observe(15).is_none());
    assert_eq!(observe(30).unwrap().count, 3);
}

#[tokio::test]
async fn session_reads_serve_all_seven_from_heads_workers_and_flow_heads() {
    let _manifest =
        super::super::super::authorization::set_test_manifest_for_test(Some(MANIFEST.to_vec()));
    for shape in ["head", "non-core-head", "worker", "flow-head"] {
        let f = indexed_fixture(shape);
        for (name, args, expected) in [
            (
                "read",
                json!({"path":"main.rs", "startLine":1, "endLine":2}),
                "session_marker",
            ),
            ("read", json!({"path":"."}), "main.rs"),
            ("outline", json!({"target":"main.rs"}), "session_marker"),
            ("outline", json!({"target":".", "files":true}), "main.rs"),
            (
                "zoom",
                json!({"batch":[{"target":"main.rs", "symbols":["session_marker", "session_leaf"]}]}),
                "session_marker",
            ),
            (
                "search",
                json!({"pattern":"session_marker", "topK":3}),
                "session_marker",
            ),
            (
                "grep",
                json!({"pattern":"session_marker", "include":"*.rs"}),
                "session_marker",
            ),
            ("glob", json!({"pattern":"**/*.rs"}), "main.rs"),
            (
                "callgraph",
                json!({"op":"callers", "path":"main.rs", "symbol":"session_leaf"}),
                "session_marker",
            ),
        ] {
            let body = query_with(&f, name, args, dispatch).await;
            assert_eq!(body["isError"], false, "{shape} {name}: {body}");
            assert_eq!(body["content"], json!([{"type":"text", "text":""}]));
            assert_eq!(body["structuredContent"].as_object().unwrap().len(), 1);
            assert!(
                body["structuredContent"]["text"]
                    .as_str()
                    .unwrap()
                    .contains(expected),
                "{shape} {name}: {body}"
            );
        }
    }
}

#[tokio::test]
async fn session_reads_media_refused_before_native_handlers() {
    let _manifest =
        super::super::super::authorization::set_test_manifest_for_test(Some(MANIFEST.to_vec()));
    let f = Fixture::new("head");
    access_grants::register(&f.policy, &f.ctx).unwrap();
    std::fs::write(f.dir.path().join("main.rs"), SOURCE).unwrap();
    // Misleading extensions ensure admission inspects bytes, not file names.
    let mut invalid_utf8 = vec![b'a'; 9000];
    invalid_utf8.push(0xff);
    for (file, bytes) in [
        ("gif.txt", b"GIF89a".to_vec()),
        ("png.txt", b"\x89PNG\r\n\x1a\n".to_vec()),
        ("jpeg.txt", b"\xff\xd8\xff".to_vec()),
        ("webp.txt", b"RIFFxxxxWEBP".to_vec()),
        ("pdf.txt", b"%PDF-1.7\n".to_vec()),
        ("binary.txt", b"binary\0data".to_vec()),
        ("invalid-utf8.txt", invalid_utf8),
        ("incomplete-utf8.txt", b"text\xe2\x82".to_vec()),
    ] {
        std::fs::write(f.dir.path().join(file), bytes).unwrap();
        for (name, args) in [
            ("read", json!({"path":file, "startLine":1, "endLine":1})),
            ("outline", json!({"target":file})),
            (
                "zoom",
                json!({"batch":[{"target":"main.rs", "symbols":["session_marker"]}, {"target":file, "symbols":["one"]}]}),
            ),
        ] {
            let body = query_with(&f, name, args, |_, _| {
                panic!("media reached native handler")
            })
            .await;
            assert_eq!(
                body,
                super::super::super::carrier::error_body("unsupported_media"),
                "{name} {file}"
            );
        }
    }
}

#[tokio::test]
async fn session_reads_outside_grants_and_asks_are_denied_on_the_outer_route() {
    let _manifest =
        super::super::super::authorization::set_test_manifest_for_test(Some(MANIFEST.to_vec()));
    for kind in ["head", "worker"] {
        for restrict in [false, true] {
            let f = Fixture::with_config(kind, |config| {
                config.file_access.outside_project = if restrict {
                    aft_base::config::OutsideProject::Refuse
                } else if kind == "head" {
                    aft_base::config::OutsideProject::Allow
                } else {
                    aft_base::config::OutsideProject::Ask
                }
            });
            access_grants::register(&f.policy, &f.ctx).unwrap();
            let outside = tempfile::tempdir().unwrap();
            let allowed = outside.path().join("allowed.txt");
            std::fs::write(&allowed, "outside grant\n").unwrap();
            // Broca workers load saved allow_paths grants even when outside-root
            // reads default to deny. Core Heads do not load those grants: their
            // control succeeds only when the setting allows outside reads.
            let grant = crate::access_policy::AccessGrant {
                path: crate::policy_path::policy_path(outside.path()),
                kind: crate::access_policy::GrantKind::Subtree,
                operation: crate::access_policy::AccessOperation::Read,
            };
            crate::db::access_grants::insert(
                &f.ctx.db().unwrap().lock().unwrap(),
                &access_grants::scope_key(&f.policy),
                &grant,
            )
            .unwrap();
            let own = read_under_policy(&f, &allowed, false);
            let native_allowed = kind == "worker" || !restrict;
            assert_eq!(
                own.success, native_allowed,
                "{kind} restrict={restrict}: {own:?}"
            );
            if !native_allowed {
                assert_eq!(own.data["code"], "path_outside_root");
            }
            let ungranted_dir = tempfile::tempdir().unwrap();
            let ungranted = ungranted_dir.path().join("ask.txt");
            std::fs::write(&ungranted, "would ask\n").unwrap();
            if kind == "worker" {
                let own_ungranted = read_under_policy(&f, &ungranted, false);
                assert_eq!(
                    own_ungranted.data["code"], "path_outside_root",
                    "{own_ungranted:?}"
                );
            }
            for path in [&allowed, &ungranted] {
                let body = query_with(&f, "read", json!({"path":path}), dispatch).await;
                assert_eq!(
                    body,
                    super::super::super::carrier::error_body("path_outside_root"),
                    "{kind} restrict={restrict}"
                );
            }
            let inside = f.dir.path().join("inside.txt");
            // A multibyte character crossing the sniffed prefix is still text.
            std::fs::write(&inside, format!("{}é\n", "a".repeat(8191))).unwrap();
            let body = query_with(&f, "read", json!({"path":inside}), dispatch).await;
            assert_eq!(body["isError"], false, "{body}");
            assert!(body["structuredContent"]["text"]
                .as_str()
                .unwrap()
                .contains("1:"));
            assert_eq!(
                read_under_policy(&f, &allowed, false).success,
                native_allowed,
                "carrier restriction must not leak to the agent"
            );
        }
    }
}

#[tokio::test]
async fn session_reads_confined_worker_keeps_native_fence_code() {
    let _manifest =
        super::super::super::authorization::set_test_manifest_for_test(Some(MANIFEST.to_vec()));
    let f = Fixture::new("worker");
    remote_policy::catalog(
        json!({"preset":"worker", "params":{"confine":"root"}}),
        &f.policy,
        &f.ctx,
    )
    .unwrap();
    let outside = tempfile::tempdir().unwrap();
    let path = outside.path().join("outside.txt");
    std::fs::write(&path, "outside\n").unwrap();
    let body = query_with(&f, "read", json!({"path":path}), dispatch).await;
    assert_eq!(
        body,
        super::super::super::carrier::error_body("path_outside_confined_root")
    );
}
