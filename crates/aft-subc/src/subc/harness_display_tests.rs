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

#[tokio::test]
async fn harness_display_is_negotiated_per_trusted_service_bind() {
    let _watcher_disabled = crate::test_env::without_project_watcher();
    let project = tempfile::tempdir().unwrap();
    let root = project.path().to_path_buf();
    let module_root = root.clone();
    let executor = Arc::new(Executor::new());
    let _actors = FixtureActors(executor.clone());
    let (mut daemon, module) = tokio::io::duplex(64 * 1024);
    // The module loop needs more than a thread's usual stack, as in AFT itself.
    let module_thread = std::thread::Builder::new().stack_size(MODULE_RUNTIME_STACK_BYTES);
    let module_thread = module_thread
        .spawn(move || {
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
                    } else {
                        Response::success("same-id", json!({"content": "note", "raw_text": "note"}))
                    }
                },
                Some(test_support::bind_config_without_indexes(&module_root)),
                false,
                usize::MAX,
                None,
                &module_root.join("storage"),
                QuiescedLsp::ReapInBackground,
                None,
                None,
                None,
            ))
        })
        .unwrap();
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
    for (channel, harness, opted, principal) in [
        (1, "opencode", false, principal()),
        (2, "opencode2", true, principal()),
        (3, "pi", true, principal()),
        (4, "claude-code", true, principal()),
        (5, "claude-code", false, principal()),
        (6, "opencode", true, Some(Principal::Unverified)),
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
            role_versions: None,
            call_mode: None,
        })
        .unwrap();
        bind["identity"]["project_root"] = json!(&root);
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
            "{}",
            String::from_utf8_lossy(&ack.body)
        );
        send(&mut daemon, FrameType::Request, channel, 1, 21, json!({
            "name": "read", "arguments": {"path":"note.txt"}, "consumer_capabilities": [CAPABILITY],
        })).await;
        replies.push(receive(&mut daemon, channel, 21).await);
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
        json!({"details": {"id":"same-id","text":"note","success":true,"content":"note"}})
    );
    assert_eq!(replies[3].body, replies[4].body);
    assert!(values[5].get("_meta").is_none());
    let mut enabled = replies[1].body.clone();
    assert!(crate::subc::harness_display_wire::take(&mut enabled).is_some());
    assert_eq!(enabled, replies[0].body);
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
