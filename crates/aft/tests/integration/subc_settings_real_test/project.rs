//! Exercises the daemon's project-settings reader and review. A supervised
//! registry peer reports temporary project and workspace directories.
use super::*;
use std::os::unix::fs::MetadataExt;
use subc_client_rs::CallOptions;
use subc_protocol::{
    manifest::ModuleManifest,
    scope::{ScopeCarrier, ScopeKind, ScopeRecord, ScopeSelector},
    BindIdentity, Flags, Frame, FrameType, ModuleHelloBody, Principal, Priority, RouteTarget,
    PROTOCOL_VERSION,
};
use tokio::net::UnixStream;

const ID: &str = "settings-fixture-project";
const SCOPE: &str = "settings-fixture-scope";
const REGISTRY_TEST: &str = "subc_settings_real_test::project::settings_registry_peer";

fn file_id(path: &Path) -> String {
    let metadata = fs::metadata(path).unwrap();
    format!("unix:{}:{}", metadata.dev(), metadata.ino())
}

async fn send(stream: &mut UnixStream, kind: FrameType, corr: u64, body: Value) {
    let frame = Frame::build(
        kind,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    subc_transport::write_frame(stream, &frame).await.unwrap();
}

#[tokio::test]
#[ignore = "supervised project registry peer launched by the real-daemon test"]
async fn settings_registry_peer() {
    let fixture = PathBuf::from(std::env::var_os("AFT_SETTINGS_PROJECT_FIXTURE").unwrap());
    let project = fixture.join("project");
    let workspace = fixture.join("workspace");
    let socket = subc_os::registration_channel::take_registration_channel()
        .unwrap()
        .unwrap()
        .into_unix_stream();
    socket.set_nonblocking(true).unwrap();
    let mut stream = UnixStream::from_std(socket).unwrap();
    let connection =
        subc_transport::connection_file::read(fixture.join("runtime/subc-connection.json"))
            .unwrap();
    subc_transport::authenticate_client(&mut stream, &connection, Duration::from_secs(5))
        .await
        .unwrap();
    let mut manifest = ModuleManifest::builder("entorhinal", "1.0.0").build();
    manifest.ready = Some(true);
    let hello = ModuleHelloBody {
        manifest,
        protocol_ver: PROTOCOL_VERSION,
        control_ops: Some(vec!["projects.enumerate".to_string()]),
        launch_nonce: None,
        module_capabilities: None,
        resume_token: None,
    };
    send(&mut stream, FrameType::Hello, 1, json!(hello)).await;
    let hello = subc_transport::read_frame(&mut stream)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        hello.header.ty,
        FrameType::HelloAck,
        "{:?}",
        String::from_utf8_lossy(&hello.body)
    );
    let scope = ScopeRecord::new(SCOPE, 1, ScopeKind::Head)
        .with_workdir(Some(project.to_string_lossy().into_owned()))
        .with_project_id(Some(ID.into()))
        .with_carriers(vec![ScopeCarrier::new(Principal::Direct)]);
    let scope_corr = 2;
    send(
        &mut stream,
        FrameType::Request,
        scope_corr,
        json!({"op":"scope.sync","generation":1,"scopes":[scope]}),
    )
    .await;
    while let Some(frame) = subc_transport::read_frame(&mut stream).await.unwrap() {
        if frame.header.ty == FrameType::Goodbye {
            break;
        }
        if frame.header.ty == FrameType::Ping {
            let reply = Frame::build(
                FrameType::Pong,
                frame.header.flags,
                0,
                0,
                frame.header.corr,
                vec![],
            )
            .unwrap();
            subc_transport::write_frame(&mut stream, &reply)
                .await
                .unwrap();
            continue;
        }
        if matches!(frame.header.ty, FrameType::Response | FrameType::Error)
            && frame.header.corr == scope_corr
        {
            let reply: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(reply["op"], "scope.sync", "{reply}");
            assert_ne!(reply["results"][0]["outcome"], "refused", "{reply}");
            fs::write(fixture.join("registry.ready"), "ready").unwrap();
            continue;
        }
        if frame.header.ty != FrameType::Request {
            continue;
        }
        let input: Value = serde_json::from_slice(&frame.body).unwrap();
        if input["op"] == "health.check" {
            send(
                &mut stream,
                FrameType::Response,
                frame.header.corr,
                json!(subc_protocol::session::ModuleControlResponse::from(
                    subc_protocol::session::HealthReport::ok()
                )),
            )
            .await;
            continue;
        }
        if input["op"] != "projects.enumerate" {
            send(
                &mut stream,
                FrameType::Error,
                frame.header.corr,
                json!(subc_protocol::ErrorBody::new(
                    "unsupported_request",
                    "fixture serves the project registry"
                )),
            )
            .await;
            continue;
        }
        let root = json!({"root":project, "remotes":[], "incarnation":{"kind":"token","value":"fixture-checkout"}, "registrationEpoch":null, "identity":"bound", "approval":{"state":"approved","journalSeq":1}, "fileId":file_id(&project)});
        send(&mut stream, FrameType::Response, frame.header.corr, json!({
            "op":"projects.enumerate", "result": {
                "projects":[{"projectId":ID,"name":"Fixture project","roots":[project],"implicit":false,"refKind":"local","workspaceId":"settings-fixture-workspace","rootRecords":[root]}],
                "workspaces":[{"workspaceId":"settings-fixture-workspace","name":"Fixture workspace","root":workspace,"fileId":file_id(&workspace),"approval":{"state":"approved","journalSeq":1}}],
                "generation":1, "incarnation":"settings-fixture-registry"
            }
        })).await;
    }
}

fn configure_fixture(fixture: &Path) {
    for root in ["project", "workspace"] {
        fs::create_dir_all(fixture.join(root).join(".cortexkit")).unwrap();
    }
    let registry_bin = fixture.join("registry-fixture");
    fixture_binary::strip_fixture_binary(&std::env::current_exe().unwrap(), &registry_bin);
    let daemon_config = fixture.join("config/cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&daemon_config).unwrap()).unwrap();
    config["modules"]["entorhinal"] = json!({
        "program":registry_bin,"args":["--ignored","--exact","--nocapture",REGISTRY_TEST,"--"],"enabled":true,
        "registration_channel":true,"env":{"AFT_SETTINGS_PROJECT_FIXTURE":fixture}
    });
    fs::write(daemon_config, config.to_string()).unwrap();
    fs::write(fixture.join("config/cortexkit/aft.jsonc"), r#"{"bash":{"env":{"SETTINGS_USER":"from_user"}},"indexes":{"trigram":false,"semantic":false,"callgraph":false}}"#).unwrap();
    fs::write(
        fixture.join("workspace/.cortexkit/aft.jsonc"),
        r#"{"bash":{"env":{"SETTINGS_WORKSPACE":"from_workspace"}}}"#,
    )
    .unwrap();
}

fn bash_text(bytes: &[u8]) -> String {
    let reply: Value = serde_json::from_slice(bytes).unwrap();
    reply["content"]
        .as_array()
        .unwrap_or_else(|| panic!("expected a Bash tool reply: {reply}"))
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
#[ignore = "requires CK_SUBC_DEV_BIN with project settings and scripted Linux approval"]
async fn subc_settings_real_daemon_reviews_and_delivers_project_settings() {
    let (daemon, consumer) = Daemon::launch(true, configure_fixture).await;
    if tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if daemon.home.path().join("registry.ready").exists()
                && consumer
                    .catalog_list()
                    .await
                    .unwrap()
                    .modules
                    .iter()
                    .filter(|row| {
                        row.is_running()
                            && row.ready
                            && matches!(row.module_id.as_str(), "aft" | "entorhinal")
                    })
                    .count()
                    == 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_err()
    {
        let registry = consumer
            .supervisor_stderr_tail("entorhinal", Some(22), Some(4096))
            .await;
        let aft = consumer
            .supervisor_stderr_tail("aft", Some(22), Some(4096))
            .await;
        panic!(
            "registry and settings not ready: registry={registry:?} aft={aft:?}; {}",
            daemon.log()
        );
    }
    let mut operator = desktop(&daemon).await;
    let stamped = approve(&mut operator, "config.stamp").await;
    eventually(&daemon, "stamped user settings active", || async {
        consumer
            .config_modules()
            .await
            .ok()?
            .modules
            .iter()
            .any(|module| module.module_id == "aft" && module.active_generation == Some(stamped))
            .then_some(())
    })
    .await;
    let route = eventually(&daemon, "scoped project route ready", || async {
        match consumer
            .open_route_scoped(
                RouteTarget::ToolProvider {
                    module_id: "aft".into(),
                },
                BindIdentity::new("runner", "settings-project-test"),
                ScopeSelector::new(
                    Principal::Reserved {
                        module_id: "entorhinal".into(),
                    },
                    SCOPE,
                    Some(1),
                ),
                CallOptions::default(),
            )
            .await
        {
            Ok(route) => Some(route),
            Err(error)
                if error
                    .route_open_refusal()
                    .is_some_and(|refusal| refusal.code == "actor_not_ready") =>
            {
                None
            }
            Err(error) => panic!("project route refused: {error:?}"),
        }
    })
    .await;
    let project_file = daemon.home.path().join("project/.cortexkit/aft.jsonc");
    for (candidate, path) in [
        (
            json!({"search":{"rerank":{"backend":"onnx"}}}),
            "/search/rerank/backend",
        ),
        (
            json!({"bash":{"changed_files":"diff"}}),
            "/bash/changed_files",
        ),
        (json!({"bash":{"env":{"PATH":"refused"}}}), "/bash/env/PATH"),
    ] {
        fs::write(&project_file, candidate.to_string()).unwrap();
        let (_, reply) = rpc(&mut operator, json!({"op":"config.plan"})).await;
        let reply = reply.to_string();
        if !reply.contains("module_review_refused") || !reply.contains(path) {
            let registry = consumer
                .supervisor_stderr_tail("entorhinal", Some(22), Some(4096))
                .await;
            panic!("expected refusal for {path}: {reply}; registry={registry:?}");
        }
    }
    fs::write(
        &project_file,
        r#"{"bash":{"env":{"SETTINGS_PROJECT":"from_project"},"filters":{"fixture":{"filter":{"matches":["printf"]},"strip":{"patterns":["^FILTER_NOISE$"]}}}}}"#,
    )
    .unwrap();
    // Bash preserves the end of the command's output even after filtering.
    let probe = serde_json::to_vec(&json!({"name":"bash","preset":"head","arguments":{"command":"printf '%s\\n' FILTER_NOISE one two three four five \"$SETTINGS_USER:$SETTINGS_WORKSPACE:${SETTINGS_PROJECT-unset}\"", "compressed":true}})).unwrap();
    let before = consumer
        .request(&route, probe.clone(), CallOptions::default())
        .await
        .unwrap();
    let before = bash_text(&before);
    assert!(
        before.lines().any(|line| matches!(
            line.trim(),
            "from_user::unset" | "from_user:from_workspace:unset"
        )),
        "{before}"
    );
    assert!(
        before.lines().any(|line| line.trim() == "FILTER_NOISE"),
        "{before}"
    );
    let generation = approve(&mut operator, "config.plan").await;
    let shown = eventually(
        &daemon,
        "approved project settings are inspectable",
        || async {
            let shown = consumer
                .config_show("aft", Some(ID.into()), None)
                .await
                .ok()?;
            (shown.base_generation == generation).then_some(shown)
        },
    )
    .await;
    assert_eq!(
        shown.effective["bash"]["env"],
        json!({"SETTINGS_USER":"from_user","SETTINGS_WORKSPACE":"from_workspace","SETTINGS_PROJECT":"from_project"})
    );
    let mut output = String::new();
    // The desktop shows approved settings before the daemon has delivered
    // them to AFT. Check the existing route, not just the desktop view.
    let applied = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let bytes = consumer
                .request(&route, probe.clone(), CallOptions::default())
                .await
                .unwrap();
            output = bash_text(&bytes);
            if output.contains("from_user:from_workspace:from_project")
                && !output.lines().any(|line| line.trim() == "FILTER_NOISE")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    if applied.is_err() {
        let aft = consumer
            .supervisor_stderr_tail("aft", Some(50), Some(12000))
            .await;
        panic!(
            "expected the running AFT route to use the approved environment and filter: {output}; aft={aft:?}"
        );
    }
}
