use super::*;
use aft_tools::harness_display::{Harness, CAPABILITY, KEY};

#[test]
fn harness_display_shell_status_does_not_repeat_the_raw_command() {
    let raw = "PASSWORD=fixture-secret sleep 5";
    let masked = "PASSWORD=[redacted] sleep 5";
    let mut result = ToolCallResult {
        text: "Task is running; last output was [redacted]".into(),
        response: Response::success("id", json!({"command": raw, "output_preview":"[redacted]"})),
    };
    for known in [true, false] {
        result.response.notices.masked_shell_command = known.then(|| masked.into());
        tool_dispatch::harness_display::attach(
            Some(Harness::Pi),
            "bash_status",
            &Value::Null,
            &mut result,
            Path::new("/fixture"),
            None,
        );
        let display = result.response.notices.harness_display.as_ref().unwrap();
        assert_eq!(
            display["details"]["command"],
            if known { json!(masked) } else { Value::Null }
        );
        assert!(!display.to_string().contains("fixture-secret"));
        assert_eq!(result.response.data["command"], raw);
    }
}

#[test]
fn personal_routes_keep_each_apps_settings_on_a_shared_root() {
    crate::subc::with_module_runtime_stack(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(check_personal_route_settings())
    })
    .unwrap();
}

async fn check_personal_route_settings() {
    let _watcher_disabled = crate::test_env::without_project_watcher();
    let (_project, root_id) = crate::subc::test_support::test_root("personal-settings");
    let root = root_id.as_path();
    let settings = root.join("protocol-user-config.json");
    let write_settings = |opencode_revision| {
        std::fs::write(&settings, serde_json::to_vec(&json!({
            "indexes":{"trigram":false,"semantic":false,"callgraph":false},
            "lsp":{"auto_install":false,"max_servers":3},
            "harnesses":{
                "opencode":{"revision_reads":opencode_revision, "bash":{"compress":opencode_revision},
                    "disabled_tools": if opencode_revision { vec![] } else { vec!["grep"] },
                    "indexes":{"trigram":true}, "lsp":{"max_servers":1}},
                "pi":{"revision_reads":!opencode_revision, "bash":{"compress":!opencode_revision},
                    "disabled_tools": if opencode_revision { vec!["grep"] } else { vec![] }}
            }
        })).unwrap()).unwrap();
    };
    write_settings(true);
    let executor = Arc::new(Executor::new());
    let _actors = FixtureActors(executor.clone());
    let (daemon, module) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(module);
    let connection = root.join("absent-connection.json");
    let storage = root.join("storage");
    let module = run_module_loop(
        read,
        write,
        &connection,
        crate::test_app(),
        executor.clone(),
        |req, ctx| match req.command.as_str() {
            "configure" => crate::commands::configure::handle_configure(&req, ctx),
            "outline" => {
                let config = ctx.config();
                // Inspect the settings at the same dispatch boundary the native handler uses.
                let values = (
                    config.revision_reads,
                    config.experimental_bash_compress,
                    config.tool_registered("grep"),
                    config.indexes.trigram,
                    config.lsp_max_servers,
                );
                Response::success(
                    &req.id,
                    json!({"text":format!("{values:?}"), "content_files":[]}),
                )
            }
            _ => panic!("unexpected dispatch: {}", req.command),
        },
        Some(settings.clone()),
        false,
        usize::MAX,
        None,
        &storage,
        QuiescedLsp::ReapInBackground,
        None,
        None,
        None,
    );
    let exercise = async {
        let mut daemon =
            crate::subc::remote_calls::wire_tests::edit_lifetime::Peer::start_with_local_settings(
                daemon,
            )
            .await;
        let host = Principal::Reserved {
            module_id: "thalamus-harness".into(),
        };
        for (channel, harness, bind, corr, expected) in [
            (1, "opencode", true, 11, true),
            (2, "pi", true, 12, false),
            (1, "opencode", false, 13, true),
            (1, "opencode", false, 14, false),
            (2, "pi", false, 15, true),
        ] {
            if bind {
                let session = format!("app-{channel}");
                let scope = subc_protocol::scope::ScopeStamp::new(
                    host.clone(),
                    session.clone(),
                    1,
                    subc_protocol::scope::ScopeKind::Head,
                )
                .with_attributes(subc_protocol::scope::ScopeAttributes::new().with_personal(true));
                let mut body = serde_json::to_value(ModuleControlRequest::RouteBind {
                    route_channel: channel,
                    epoch: 1,
                    target: RouteTarget::ToolProvider {
                        module_id: "aft".into(),
                    },
                    identity: subc_protocol::BindIdentity::new(harness, session),
                    principal: Some(host.clone()),
                    consumer_capabilities: Some(vec!["asks_person/v1".into()]),
                    admission_facts: Default::default(),
                    scope: Some(scope),
                    role_versions: Some([("tool-provider".into(), "v1".into())].into()),
                    call_mode: None,
                })
                .unwrap();
                stamp_bind_workdir_for_test(&mut body, root);
                let ack = daemon.call(0, u64::from(channel), body).await;
                assert_eq!(
                    ack.header.ty,
                    FrameType::Response,
                    "{}",
                    String::from_utf8_lossy(&ack.body)
                );
            }
            if corr == 14 {
                write_settings(false);
                let ctx = executor.actor_context(&root_id).unwrap();
                let reload = crate::config_live::reload_config_now(&ctx);
                assert!(
                    matches!(reload, crate::config_live::ReloadOutcome::Reloaded { .. }),
                    "{reload:?}"
                );
            }
            let frame = daemon
                .call(channel, corr, json!({"op":"tool.catalog", "preset":"head"}))
                .await;
            assert_eq!(
                frame.header.ty,
                FrameType::Response,
                "{}",
                String::from_utf8_lossy(&frame.body)
            );
            let catalog: Value = serde_json::from_slice(&frame.body).unwrap();
            let read = catalog["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == "read")
                .unwrap();
            assert_eq!(
                read["input_schema"]["properties"].get("ref").is_some(),
                expected,
                "{harness} after bind={bind}"
            );
            assert_eq!(
                catalog["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == "grep"),
                expected
            );
            let frame = daemon.call(channel, corr + 10, json!({"op":"tool.call","preset":"head","name":"outline","arguments":{"target":"."}})).await;
            assert_eq!(
                frame.header.ty,
                FrameType::Response,
                "{}",
                String::from_utf8_lossy(&frame.body)
            );
            let reply: Value = serde_json::from_slice(&frame.body).unwrap();
            let values = (expected, expected, expected, false, 3);
            assert!(
                reply["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{values:?}")),
                "{harness} after bind={bind}: {reply}"
            );
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(module, exercise)
    })
    .await
    .unwrap();
    result.unwrap();
}

#[tokio::test]
async fn harness_display_is_negotiated_per_trusted_service_bind() {
    let _watcher_disabled = crate::test_env::without_project_watcher();
    let project = tempfile::tempdir().unwrap();
    let root = project.path().to_path_buf();
    let user_config = root.join("protocol-user-config.json");
    std::fs::write(
        &user_config,
        serde_json::to_vec(&json!({
            "indexes": {"trigram": false, "semantic": false, "callgraph": false},
            "lsp": {"auto_install": false},
            "sandbox": {"profile": {"head": "off"}},
            "bash": {"compress": false},
        }))
        .unwrap(),
    )
    .unwrap();
    let module_root = root.clone();
    let executor = Arc::new(Executor::new());
    let _actors = FixtureActors(executor.clone());
    let (mut daemon, module) = tokio::io::duplex(64 * 1024);
    let module_thread = crate::subc::task_scope_runtime::spawn_module_loop(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (read, write) = tokio::io::split(module);
        runtime.block_on(run_module_loop(
            read,
            write,
            &module_root.join("absent-connection.json"),
            crate::test_app(),
            executor,
            |request, ctx| {
                if request.command == "configure" {
                    crate::commands::configure::handle_configure(&request, ctx)
                } else if request.command == "bash" {
                    crate::commands::bash::handle(&request, ctx)
                } else {
                    let mut data = json!({"content": "note"});
                    if request.params["raw_text"] == true {
                        data["raw_text"] = json!("raw note\n");
                    }
                    Response::success("same-id", data)
                }
            },
            Some(user_config),
            false,
            usize::MAX,
            None,
            &module_root.join("storage"),
            QuiescedLsp::ReapInBackground,
            None,
            None,
            None,
        ))
    });
    async fn receive(daemon: &mut tokio::io::DuplexStream, channel: u16, corr: u64) -> Frame {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let frame = read_frame(daemon).await.unwrap().unwrap();
                if frame.header.channel == channel && frame.header.corr == corr {
                    return frame;
                }
            }
        })
        .await
        .expect("route response timed out")
    }
    async fn send(
        daemon: &mut tokio::io::DuplexStream,
        ty: FrameType,
        channel: u16,
        epoch: u32,
        corr: u64,
        body: Value,
    ) {
        let frame = Frame::build(
            ty,
            control_flags(),
            channel,
            epoch,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        write_frame(daemon, &frame).await.unwrap();
    }
    assert_eq!(
        receive(&mut daemon, 0, HELLO_CORR).await.header.ty,
        FrameType::Hello
    );
    send(
        &mut daemon,
        FrameType::HelloAck,
        0,
        0,
        HELLO_CORR,
        json!({}),
    )
    .await;
    let principal = || {
        Some(Principal::Reserved {
            module_id: "thalamus-harness".into(),
        })
    };
    let mut replies = Vec::new();
    let mut catalogs = Vec::new();
    for (channel, harness, opted, principal) in [
        (1, "opencode", false, principal()),
        (2, "opencode2", true, principal()),
        (3, "pi", true, principal()),
        (4, "claude-code", true, principal()),
        (5, "claude-code", false, principal()),
        (6, "runner", true, Some(Principal::Unverified)),
        (7, "pi", false, principal()),
        (8, "antigravity", true, principal()),
        (
            9,
            "pi",
            true,
            Some(Principal::Reserved {
                module_id: "thalamus-pi".into(),
            }),
        ),
        (
            10,
            "broca",
            true,
            Some(Principal::Reserved {
                module_id: "broca".into(),
            }),
        ),
        (
            11,
            "opencode",
            true,
            Some(Principal::Reserved {
                module_id: "unlisted-module".into(),
            }),
        ),
    ] {
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            identity: subc_protocol::BindIdentity::new(harness, "display-session"),
            principal,
            consumer_capabilities: opted.then(|| vec![CAPABILITY.into()]),
            admission_facts: Default::default(),
            scope: None,
            role_versions: (harness == "pi")
                .then(|| [("tool-provider".into(), "v1".into())].into()),
            call_mode: None,
        })
        .unwrap();
        crate::subc::stamp_bind_workdir_for_test(&mut bind, &root);
        send(
            &mut daemon,
            FrameType::Request,
            0,
            0,
            u64::from(channel),
            bind,
        )
        .await;
        let ack = receive(&mut daemon, 0, u64::from(channel)).await;
        assert_eq!(
            ack.header.ty,
            FrameType::Response,
            "{harness}: {}",
            String::from_utf8_lossy(&ack.body)
        );
        let mut call = json!({
            "name": "read", "preset": "head", "arguments": {"path":"note.txt"},
        });
        if harness == "pi" {
            call["op"] = json!("tool.call");
        } else {
            call["consumer_capabilities"] = json!([CAPABILITY]);
        }
        send(&mut daemon, FrameType::Request, channel, 1, 21, call).await;
        let reply = receive(&mut daemon, channel, 21).await;
        assert_eq!(
            reply.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        let result: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(result["isError"], false, "{harness}: {result}");
        replies.push(reply);
        if [2, 3, 7].contains(&channel) {
            send(
                &mut daemon,
                FrameType::Request,
                channel,
                1,
                22,
                json!({
                    "op": "tool.catalog", "preset": "head",
                }),
            )
            .await;
            let frame = receive(&mut daemon, channel, 22).await;
            assert_eq!(
                frame.header.ty,
                FrameType::Response,
                "{}",
                String::from_utf8_lossy(&frame.body)
            );
            catalogs.push(serde_json::from_slice::<Value>(&frame.body).unwrap());
        }
    }
    let values: Vec<Value> = replies
        .iter()
        .map(|frame| serde_json::from_slice(&frame.body).unwrap())
        .collect();
    assert!(values[0].get("_meta").is_none());
    assert_eq!(
        values[1]["_meta"][KEY],
        json!({"metadata": {"title":"note.txt"}})
    );
    assert_eq!(
        values[2]["_meta"][KEY],
        json!({"details": {"id":"same-id","text":"note","success":true,"content":"note"}, "structured": "raw note\n"})
    );
    assert_eq!(replies[3].body, replies[4].body);
    assert!(values[5].get("_meta").is_none());
    assert!(values[6].get("_meta").is_none());
    for value in &values[7..10] {
        assert_eq!(value["content"][0]["text"], "note", "{value}");
    }
    assert!(values[10].get("_meta").is_none());
    assert!(values[10].get("structuredContent").is_none());
    let pi_output_schemas: Value = serde_json::from_str(include_str!(
        "../../../../test-vectors/harness-display-v1/pi/output-schemas.json"
    ))
    .unwrap();
    for (index, catalog) in catalogs.iter().enumerate() {
        let names: Vec<_> = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["_meta"][KEY]["output_schema"].is_object())
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        if index % 2 == 0 {
            assert!(names.is_empty(), "{names:?}");
        } else {
            for name in ["bash", "read", "grep"] {
                assert!(names.contains(&name), "{names:?}");
            }
            assert!(
                names.contains(&"search") || names.contains(&"aft_search"),
                "{names:?}"
            );
            for tool in catalog["tools"].as_array().unwrap() {
                let name = tool["name"].as_str().unwrap();
                let schema_name = match name {
                    "powershell" => "bash",
                    "aft_search" => "search",
                    name => name,
                };
                assert_eq!(
                    tool["_meta"][KEY].get("output_schema"),
                    pi_output_schemas.get(schema_name),
                    "Pi output schema for {name}"
                );
            }
        }
    }
    let mut pi_catalog = catalogs[1].clone();
    for tool in pi_catalog["tools"].as_array_mut().unwrap() {
        if tool["_meta"][KEY].is_object() {
            tool.as_object_mut().unwrap().remove("_meta");
        }
    }
    assert_eq!(pi_catalog, catalogs[2]);
    let mut pi_reply = replies[2].body.clone();
    assert!(crate::subc::harness_display_wire::take(&mut pi_reply).is_some());
    assert_eq!(pi_reply, replies[6].body);
    let mut enabled = replies[1].body.clone();
    assert!(crate::subc::harness_display_wire::take(&mut enabled).is_some());
    assert_eq!(enabled, replies[0].body);
    #[cfg(unix)]
    {
        send(&mut daemon, FrameType::Request, 3, 1, 23, json!({
            "op": "tool.call", "name": "bash", "preset": "head", "arguments": {"command":"printf 'first line\n%01100000d\n' 0", "description":"Print a long line"},
        })).await;
        let frame = receive(&mut daemon, 3, 23).await;
        let value: Value = serde_json::from_slice(&frame.body).unwrap();
        let script = &value["_meta"][KEY]["structured"];
        assert_eq!(
            script["output"], "first line\n",
            "{}",
            value["content"][0]["text"]
        );
        assert_eq!(script["truncated"], true);
        assert!(
            Path::new(script["full_output_path"].as_str().unwrap())
                .metadata()
                .unwrap()
                .len()
                > 1024 * 1024
        );
        assert!(value["structuredContent"]
            .get("structured_output")
            .is_none());
    }
    drop(daemon);
    module_thread.join().unwrap().unwrap();
}

#[test]
fn harness_display_replays_only_to_the_same_form_and_never_displaces_the_reply() {
    let route = route_key(4, 2);
    let mut response = Response::success("id", json!({"text":"note", "extra":"field"}));
    let metadata = json!({"metadata":{"title":"file.txt"}});
    response.notices.harness_display = Some(Box::new(metadata.clone()));
    let result = ToolCallResult {
        text: "note".into(),
        response,
    };
    let policy = |form| wire::ToolResponsePolicy {
        harness_display: form,
        ..wire::ToolResponsePolicy::for_retention()
    };
    let build = |form, limit| {
        wire::build_tool_response_frame_with_limit(
            PROTOCOL_VERSION,
            route,
            12,
            control_flags(),
            &result,
            policy(form),
            limit,
        )
        .unwrap()
    };
    let caps = Some(Harness::OpenCode);
    let mut record = build(caps, 4096);
    let source = record.tool_result_source_for_retention().unwrap();
    let mut bytes = record.body.clone();
    record.append_retained_display(&mut bytes);
    let saved = Frame::build(FrameType::Response, control_flags(), 4, 2, 12, bytes).unwrap();
    let original = project_frame(record);
    let baseline = project_frame(build(None, 4096));
    for form in [caps, None, Some(Harness::Pi)] {
        let replay = project_frame(wire::WriterFrame::retained_tool_response_with_source(
            saved.clone(),
            policy(form),
            None,
            source.clone(),
        ));
        assert_eq!(
            replay.body,
            if form == caps { &original } else { &baseline }.body
        );
        let custody = policy(form).project_custody_body(serde_json::to_vec(&json!({"entries": [{"result": serde_json::from_slice::<Value>(&saved.body).unwrap()}]})).unwrap()).unwrap();
        let result: Value = serde_json::from_slice(&custody).unwrap();
        assert_eq!(
            result["entries"][0]["result"]["_meta"][KEY],
            if form == caps {
                metadata.clone()
            } else {
                Value::Null
            }
        );
    }
    let constrained = project_frame(build(caps, baseline.body.len()));
    assert_eq!(constrained.body, baseline.body);
    assert!(serde_json::to_value(&result.response)
        .unwrap()
        .get("_meta")
        .is_none());
}

#[test]
fn structured_result_is_live_only_even_when_details_are_retained() {
    let route = route_key(4, 2);
    let details = json!({"details": {"task_id": "finished-task"}});
    let mut response = Response::success("id", json!({"output":"finished"}));
    response.notices.harness_display = Some(Box::new(json!({
        "details": details["details"],
        "structured": {"output":"script-only-prefix"},
    })));
    let policy = wire::ToolResponsePolicy {
        harness_display: Some(Harness::Pi),
        ..wire::ToolResponsePolicy::for_retention()
    };
    let result = ToolCallResult {
        text: "finished".into(),
        response,
    };
    let mut frame = wire::build_tool_response_frame_with_limit(
        PROTOCOL_VERSION,
        route,
        12,
        control_flags(),
        &result,
        policy,
        4096,
    )
    .unwrap();
    let source = frame.tool_result_source_for_retention().unwrap().unwrap();
    assert!(!source
        .windows(b"script-only-prefix".len())
        .any(|bytes| bytes == b"script-only-prefix"));
    let mut saved = frame.body.clone();
    frame.append_retained_display(&mut saved);
    assert_eq!(harness_display_wire::take(&mut saved), Some(details));
    let mut live = project_frame(frame).body;
    let display = harness_display_wire::take(&mut live).unwrap();
    assert_eq!(display["structured"]["output"], "script-only-prefix");
}

#[test]
fn structured_file_results_keep_the_masked_values_not_denied_material() {
    let denied = "private-file-or-value";
    let mask = "<REDACTED_SECRET>";
    for (tool, data, field) in [
        ("read", json!({"raw_text": mask, "unprojected": denied}), ""),
        (
            "grep",
            json!({"matches": [
            {"file": "ok.txt", "line": 1, "column": 1, "line_text": mask, "match_text": mask},
            {"file": denied, "line": 1, "column": 1, "line_text": denied, "match_text": denied},
        ], "output_byte_capped": true, "rendered_matches": 1}),
            "/matches/0/line_text",
        ),
        (
            "search",
            json!({"results": [{"file": "ok.txt", "snippet": mask, "internal": denied}], "skipped_files": [denied]}),
            "/results/0/snippet",
        ),
    ] {
        let mut result = ToolCallResult {
            text: mask.into(),
            response: Response::success("id", data),
        };
        tool_dispatch::harness_display::attach(
            Some(Harness::Pi),
            tool,
            &Value::Null,
            &mut result,
            Path::new("/fixture"),
            None,
        );
        let structured = &result.response.notices.harness_display.unwrap()["structured"];
        assert_eq!(
            structured.pointer(field).and_then(Value::as_str),
            Some(mask)
        );
        assert!(
            !structured.to_string().contains(denied),
            "{tool}: {structured}"
        );
        assert_eq!(result.text, mask);
    }
}
