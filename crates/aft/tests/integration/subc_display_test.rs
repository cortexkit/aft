#![cfg(unix)]

//! Exercise publication from the module's real route bind and tool-call entry.
use std::process::{Command, Stdio};
use std::time::Duration;

use cortexkit_role_tool_display::{validate_write, DisplayKind, DisplayLimits, DisplayWrite};
use cortexkit_role_tool_provider::call_yield::PERSON_MESSAGE;
use serde_json::{json, Value};
use subc_protocol::session::{ModuleControlRequest, ModuleControlResponse};
use subc_protocol::{
    BindIdentity, Flags, Frame, FrameType, ModuleHelloAckBody, Principal, Priority, RouteTarget,
    PROTOCOL_VERSION,
};
use subc_transport::authenticate_server;
use tokio::net::{TcpListener, TcpStream};

use super::subc_detach_test::{
    control_flags, read_any_frame_timeout, send_frame, write_raw_connection_file,
    write_user_config, ModuleProcess,
};

// The remote-enabled bash digest from the pre-description catalog at df341f683a.
const BASH_PIN: &str =
    "tp2:bash:cebeb236d3bf04f485cb73982ac064961bd78e84cfa2b72f25290a5c3b937f5e:3";
const RUNNER_RESTART: &str = "runner_restart";

async fn respond(stream: &mut TcpStream, request: &Frame, value: Value) {
    send_frame(
        stream,
        Frame::build_with_version(
            request.header.ver,
            FrameType::Response,
            request.header.flags,
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap(),
    )
    .await;
}

async fn request(stream: &mut TcpStream, channel: u16, corr: u64, value: Value) -> Frame {
    send_request(stream, channel, corr, value).await;
    loop {
        let frame = read_any_frame_timeout(stream, "module response").await;
        if frame.header.corr == corr
            && matches!(frame.header.ty, FrameType::Response | FrameType::Error)
        {
            assert_eq!(
                frame.header.ty,
                FrameType::Response,
                "{}",
                String::from_utf8_lossy(&frame.body)
            );
            return frame;
        }
    }
}

async fn send_request(stream: &mut TcpStream, channel: u16, corr: u64, value: Value) {
    send_frame(
        stream,
        Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            channel,
            if channel == 0 { 0 } else { 1 },
            corr,
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap(),
    )
    .await;
}

async fn wait_for_ready_root(stream: &mut TcpStream, root: &std::path::Path) {
    let root = std::fs::canonicalize(root).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut corr = 1000;
    loop {
        let frame = request(
            stream,
            0,
            corr,
            serde_json::to_value(ModuleControlRequest::HealthCheck {}).unwrap(),
        )
        .await;
        corr += 1;
        let report: Value = serde_json::from_slice(&frame.body).unwrap();
        if report["metrics"]["stale"] != true
            && report["metrics"]["roots"].as_array().is_some_and(|roots| {
                roots
                    .iter()
                    .any(|entry| entry["project_root"] == json!(root) && entry["state"] == "ready")
            })
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "root never became ready: {report}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn fake_display(
    mut stream: TcpStream,
    mut frame: Frame,
    writes: tokio::sync::mpsc::UnboundedSender<DisplayWrite>,
) {
    let limits = DisplayLimits::new(16_384, 3_145_728, 16_384, 0);
    loop {
        if frame.header.ty == FrameType::Goodbye {
            return;
        }
        if frame.header.ty == FrameType::Ping {
            send_frame(
                &mut stream,
                Frame::build(
                    FrameType::Pong,
                    frame.header.flags,
                    0,
                    0,
                    frame.header.corr,
                    vec![],
                )
                .unwrap(),
            )
            .await;
            let Ok(Some(next)) = crate::subc_fake::read_frame(&mut stream).await else {
                return;
            };
            frame = next;
            continue;
        }
        assert_eq!(
            frame.header.ty,
            FrameType::Request,
            "unexpected fake display frame type"
        );
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        let reply = match body["op"].as_str().or(body["name"].as_str()) {
            Some("catalog.list") => json!({
                "op":"catalog.list", "generation":1,
                "modules":[{"module_id":"occipital", "ready":true, "roles":[], "control_ops":[], "capabilities": {
                    "provides":[cortexkit_role_tool_display::TOOL_DISPLAY_CAPABILITY],
                    "requires":[], "must_never_reach":[]
                }}], "subc_ops":["catalog.list","route.open"]
            }),
            Some("route.open") => {
                assert_eq!(
                    body["target"],
                    json!({"kind":"tool_provider","module_id":"occipital"})
                );
                assert_eq!(body["consumer_identity"]["module_id"], "aft");
                assert_eq!(
                    body["consumer_identity"]["launch_nonce"],
                    "display-test-nonce"
                );
                json!({"op":"route.open","route_channel":42,"route_epoch":1})
            }
            Some("role.describe") => json!({"tool_display":limits}),
            Some("display.write") => {
                // Decode the wire arguments with the same crate as the store,
                // not a permissive JSON object that could hide an invalid frame.
                let write: DisplayWrite =
                    serde_json::from_value(body["arguments"].clone()).unwrap();
                validate_write(&write, &limits).expect("store accepts display.write");
                writes.send(write).unwrap();
                json!({"result":"stored"})
            }
            Some("route.close") => json!({"op":"route.close"}),
            // A search index that starts late asks whether Local AI Engine is
            // installed. Here it isn't.
            Some("supervisor.list") => {
                json!({"op":"supervisor.list","generation":1,"modules":[]})
            }
            other => panic!("unexpected display request {other:?}: {body}"),
        };
        respond(&mut stream, &frame, reply).await;
        let Ok(Some(next)) = crate::subc_fake::read_frame(&mut stream).await else {
            return;
        };
        frame = next;
    }
}

async fn run_display_case(switch: Option<&str>, yielded: Option<(&str, bool)>) {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let conn = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    write_user_config(config.path(), storage.path());
    let listener: TcpListener = write_raw_connection_file(conn.path()).await;
    let connection_path = conn.path().join("subc-connection.json");
    let mut connection =
        subc_transport::connection_file::read_for_client(&connection_path).unwrap();
    // The SDK gates route.open on a semver daemon version, including for a
    // fake store. The raw module-only fixture uses a non-version test label.
    connection.daemon_ver = "0.39.0".into();
    subc_transport::connection_file::write_atomic(&connection_path, &connection).unwrap();
    let (modules_tx, mut modules) = tokio::sync::mpsc::unbounded_channel();
    let (writes_tx, mut writes) = tokio::sync::mpsc::unbounded_channel();
    let daemon = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted.unwrap();
                    let modules = modules_tx.clone();
                    let writes = writes_tx.clone();
                    connections.spawn(async move {
                        if authenticate_server(&mut stream, &[0x42; subc_transport::KEY_LEN],
                            &[0x24; subc_transport::DAEMON_ID_LEN], "0.39.0", Duration::from_secs(5)).await.is_err() {
                            return;
                        }
                        // Startup probes can authenticate and close without a
                        // frame. They are not module or display connections.
                        let Ok(Ok(Some(first))) = tokio::time::timeout(
                            Duration::from_secs(5), crate::subc_fake::read_frame(&mut stream)
                        ).await else { return; };
                        if first.header.ty == FrameType::Hello {
                            modules.send((stream, first)).unwrap();
                        } else {
                            let body: Value = serde_json::from_slice(&first.body).unwrap();
                            if body["op"] == "catalog.list" || body["target"]["module_id"] == "occipital" {
                                fake_display(stream, first, writes).await;
                            } else {
                                crate::subc_fake::serve_without_modules(stream, first).await;
                            }
                        }
                    });
                }
                Some(result) = connections.join_next() => result.unwrap(),
            }
        }
    });
    let mut command = Command::new(crate::test_helpers::aft_binary::aft_binary());
    command
        .arg("--subc")
        .arg(conn.path().join("subc-connection.json"))
        .env("SUBC_MODULE_ID", "aft")
        .env("SUBC_LAUNCH_NONCE", "display-test-nonce")
        .env_remove("SUBC_LAUNCH_NONCE_FD")
        .env_remove("AFT_TOOL_DISPLAY")
        .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
        .env("XDG_CONFIG_HOME", config.path())
        .env("XDG_DATA_HOME", data.path())
        .env("AFT_STORAGE_DIR", storage.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(switch) = switch {
        command.env("AFT_TOOL_DISPLAY", switch);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let _module = ModuleProcess {
        child: command.spawn().unwrap(),
    };
    // A loaded CI runner can take longer to start the module and send its Hello:
    // on 10 Dec a Linux shard ran a neighbouring display test for 40 s, and this
    // wait expired at 30 s before the module connected.
    let (mut stream, hello) = tokio::time::timeout(Duration::from_secs(120), modules.recv())
        .await
        .unwrap()
        .unwrap();
    send_frame(
        &mut stream,
        Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            hello.header.corr,
            serde_json::to_vec(&ModuleHelloAckBody {
                negotiated_ver: PROTOCOL_VERSION,
                subc_ops: vec![],
                subc_capabilities: vec![],
                storage: None,
                machine_id: None,
                resume_token: None,
            })
            .unwrap(),
        )
        .unwrap(),
    )
    .await;
    if let Some((reason, exit_immediately)) = yielded {
        assert_yielded_bash_display(
            &mut stream,
            &mut writes,
            project.path(),
            reason,
            exit_immediately,
        )
        .await;
        daemon.abort();
        let _ = daemon.await;
        return;
    }
    for (index, runner) in ["broca", "thalamus-harness"].into_iter().enumerate() {
        let channel = index as u16 + 1;
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            identity: BindIdentity::new("opencode", format!("display-{runner}")),
            principal: Some(Principal::Reserved {
                module_id: runner.into(),
            }),
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope: None,
            role_versions: Some([("tool-provider".into(), "v1".into())].into()),
            call_mode: None,
        })
        .unwrap();
        bind["identity"]["project_root"] = json!(project.path());
        request(&mut stream, 0, 10 + index as u64, bind).await;
        wait_for_ready_root(&mut stream, project.path()).await;
        let call_key = format!("display-lineage:{index}");
        let mut arguments = json!({"command":"printf display-ok","compressed":false});
        if runner == "broca" {
            arguments["description"] = json!("Print the display completion marker");
        }
        let response = request(
            &mut stream,
            channel,
            20 + index as u64,
            json!({
                "op":"tool.call", "name":"bash", "arguments":arguments,
                "call_key":call_key, "schema_pin":BASH_PIN,
            }),
        )
        .await;
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["isError"], false, "{runner} bash failed: {body}");
        if switch != Some("0") {
            let write = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let write = writes.recv().await.expect("fake display alive");
                    if write.kind == DisplayKind::Record && write.call_key == call_key {
                        break write;
                    }
                }
            })
            .await;
            let write = match write {
                Ok(write) => write,
                Err(_) => {
                    let report = request(
                        &mut stream,
                        0,
                        80 + index as u64,
                        serde_json::to_value(ModuleControlRequest::HealthCheck {}).unwrap(),
                    )
                    .await;
                    panic!(
                        "runner record never reached the display module: {}",
                        serde_json::from_slice::<Value>(&report.body).unwrap()["metrics"]
                            ["display"]
                    );
                }
            };
            assert_eq!(
                write.runner,
                Principal::Reserved {
                    module_id: runner.into()
                }
            );
            assert_eq!(write.schema_pin, BASH_PIN);
            assert!(write.body.get("tail").is_none());
            let completion = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let write = writes.recv().await.expect("fake display alive");
                    if write.kind == DisplayKind::Completion && write.call_key == call_key {
                        break write;
                    }
                }
            })
            .await
            .expect("bash reply never reached the display as a completion");
            assert_eq!(completion.body["tail"], json!([{"text":"display-ok"}]));
        }
    }
    let report = request(
        &mut stream,
        0,
        100,
        serde_json::to_value(ModuleControlRequest::HealthCheck {}).unwrap(),
    )
    .await;
    assert!(
        report.body.len() <= 12 * 1024,
        "health report exceeded 12 KiB"
    );
    let response: ModuleControlResponse = serde_json::from_slice(&report.body).unwrap();
    let report = response.health_report().unwrap();
    let metrics = report.metrics.as_ref().unwrap();
    let display = &metrics["display"];
    assert_eq!(display["enabled"], switch != Some("0"));
    if switch == Some("0") {
        assert_eq!(display["reason"], "opt_out");
        assert_eq!(display["counters"]["register_opt_out"], 2);
        assert!(
            tokio::time::timeout(Duration::from_millis(500), writes.recv())
                .await
                .is_err(),
            "opted-out module published a record"
        );
    } else {
        assert!(display["counters"]["admitted"].as_u64().unwrap() >= 2);
        assert!(display["counters"]["stored"].as_u64().unwrap() >= 1);
    }
    daemon.abort();
    let _ = daemon.await;
}

async fn assert_yielded_bash_display(
    stream: &mut TcpStream,
    writes: &mut tokio::sync::mpsc::UnboundedReceiver<DisplayWrite>,
    root: &std::path::Path,
    reason: &str,
    exit_immediately: bool,
) {
    const CALL_KEY: &str = "display-yield:original-bash";
    let runner = Principal::Reserved {
        module_id: "thalamus-harness".into(),
    };
    let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
        route_channel: 1,
        epoch: 1,
        target: RouteTarget::ToolProvider {
            module_id: "aft".into(),
        },
        identity: BindIdentity::new("opencode2", "display-yield-session"),
        principal: Some(runner.clone()),
        consumer_capabilities: Some(
            [
                "tool-result/v1",
                "held-reply/v1",
                "call-yield/v1",
                "held-release/v1",
            ]
            .map(str::to_owned)
            .to_vec(),
        ),
        admission_facts: Default::default(),
        scope: Some(
            serde_json::from_value(json!({
                "owner": {"kind":"reserved", "module_id":"prefrontal"},
                "ref":"display-yield-head", "scope_epoch":1, "kind":"head",
                "attributes":{"agent_id":"display-yield-head"}, "owner_authorized":true,
            }))
            .unwrap(),
        ),
        role_versions: Some([("tool-provider".into(), "v1".into())].into()),
        call_mode: Some(subc_protocol::call_mode::CallMode::Classic),
    })
    .unwrap();
    bind["identity"]["project_root"] = json!(root);
    request(stream, 0, 10, bind).await;
    wait_for_ready_root(stream, root).await;

    let started = root.join("started");
    let release = root.join("release");
    let gate =
        crate::test_helpers::test_gate::gate(&format!("'{}'", release.display()), "sleep 0.05");
    let command = format!(
        "touch '{}'; {gate}; printf display-yield-done",
        started.display()
    );
    send_request(stream, 1, 20, json!({
        "name":"bash", "preset":"head", "call_key":CALL_KEY, "schema_pin":BASH_PIN,
        "arguments":{"command":command, "description":"Wait for the test to release this command", "wait":true, "timeout":60000},
    })).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while !started.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bash did not start");

    let reply = yield_bash(stream, reason, CALL_KEY).await;
    if exit_immediately {
        std::fs::write(&release, "").unwrap();
    }
    let task = if reason == RUNNER_RESTART {
        assert_eq!(reply["held"]["yielded"], true, "{reply}");
        reply["held"]["detail"]["task_id"].as_str().unwrap()
    } else {
        let text = reply["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Detached because a user message arrived."),
            "{reply}"
        );
        text.strip_prefix("Foreground bash is running in background as ")
            .and_then(|handoff| handoff.split_whitespace().next())
            .expect("the handoff reply names the task")
            .trim_end_matches('.')
    };
    assert!(task.starts_with("bash-"), "{reply}");
    let record = wait_for_display(writes, CALL_KEY, DisplayKind::Record).await;
    assert_eq!(record.runner, runner);
    assert_eq!(record.schema_pin, BASH_PIN);
    assert_eq!(
        record.body["phase"], "background_started",
        "{:?}",
        record.body
    );
    assert_eq!(
        record.body.get("taskId").and_then(Value::as_str),
        Some(task),
        "{:?}",
        record.body
    );
    assert!(record.body.get("exitCode").is_none());

    if !exit_immediately {
        std::fs::write(&release, "").unwrap();
    }
    let completion = wait_for_display(writes, CALL_KEY, DisplayKind::Completion).await;
    assert_eq!(
        completion.body["phase"], "background_finished",
        "{:?}",
        completion.body
    );
    assert_eq!(completion.body["taskId"], task);
    assert_eq!(completion.body["exitCode"], 0);
    assert_eq!(completion.body["outcome"], "success");
}

async fn yield_bash(stream: &mut TcpStream, reason: &str, call_key: &str) -> Value {
    let mut bash = None;
    for corr in 100..200 {
        send_request(
            stream,
            1,
            corr,
            json!({
                "name":"tool.yield", "arguments":{"call_key":call_key, "reason":reason},
            }),
        )
        .await;
        loop {
            let frame = read_any_frame_timeout(stream, "yield and original bash replies").await;
            if frame.header.channel != 1 || frame.header.ty != FrameType::Response {
                continue;
            }
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            if frame.header.corr == 20 {
                bash = Some(body);
            } else if frame.header.corr == corr {
                if body["answer"] != "accepted" {
                    assert_eq!(body["reason"], "not_waiting", "{body}");
                    break;
                }
                return match bash {
                    Some(reply) => reply,
                    None => loop {
                        let frame = read_any_frame_timeout(stream, "original bash reply").await;
                        if frame.header.channel == 1 && frame.header.corr == 20 {
                            break serde_json::from_slice(&frame.body).unwrap();
                        }
                    },
                };
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("yield was never accepted for {call_key}");
}

async fn wait_for_display(
    writes: &mut tokio::sync::mpsc::UnboundedReceiver<DisplayWrite>,
    call_key: &str,
    kind: DisplayKind,
) -> DisplayWrite {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let write = writes.recv().await.expect("fake display alive");
            if write.call_key == call_key && write.kind != DisplayKind::Detail {
                assert_eq!(
                    write.kind, kind,
                    "out of order display write: {:?}",
                    write.body
                );
                return write;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind:?} display write for {call_key}"))
}

#[tokio::test]
async fn display_default_module_delivers_real_runner_calls() {
    run_display_case(None, None).await;
}

#[tokio::test]
async fn display_explicit_opt_in_delivers_real_runner_calls() {
    run_display_case(Some("1"), None).await;
}

#[tokio::test]
async fn display_explicit_opt_out_counts_real_runner_calls() {
    run_display_case(Some("0"), None).await;
}

#[tokio::test]
async fn display_yielded_bash_records_background_start_and_finish() {
    run_display_case(None, Some((PERSON_MESSAGE, false))).await;
}

#[tokio::test]
async fn display_yielded_bash_records_running_hold_and_finish_on_runner_restart() {
    run_display_case(None, Some((RUNNER_RESTART, false))).await;
}

#[tokio::test]
async fn display_yielded_bash_that_exits_immediately_still_publishes_launch_first() {
    run_display_case(None, Some((PERSON_MESSAGE, true))).await;
}
