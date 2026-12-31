use super::*;
use subc_protocol::{Flags, Frame, FrameType, Priority};

const RUN: &str = "AFT_TEST_APPROVED_OLD_NAMES";
const MARKER: &str = "private-marker-not-a-boolean";
const APPROVED: &str = r#"{"memory":"lean","disabled_tools":[],"indexes":{"callgraph":false},"semantic_search":false,"search_index":false,"callgraph_store":"private-marker-not-a-boolean"}"#;
const UNAPPROVED: &str = r#"{"memory":"balanced","semantic_search":true,"search_index":true}"#;

pub(in crate::tool_provider_subc_e2e) async fn approved_old_names_count_without_rewriting() {
    if let Ok(case) = std::env::var(RUN) {
        let (home, program): (PathBuf, PathBuf) = serde_json::from_str(&case).unwrap();
        return starts_protected(&home, &program).await;
    }
    let program = fixture_binary::small_aft_binary(&aft_binary::source_binary());
    let (_temp, home, _project) = fresh_hermetic_home();
    // The scripted approval provider requires the executable name to start
    // with `ckdev-`. Keep the copy in the writable fixture for runner cleanup.
    let binary = home.join("tmp/ckdev-settings-test");
    std::fs::copy(std::env::current_exe().unwrap(), &binary).unwrap();
    let output = Command::new(binary)
        .args(["--ignored", "--nocapture", "--exact"])
        .arg("tool_provider_subc_e2e::settings_real_daemon_approved_old_names_count_without_rewriting")
        .env(RUN, json!([home, program]).to_string())
        .env("SUBC_TEST_CONFIG_GATE", "1")
        .env("HOME", home.join("home"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}"
    );
}

async fn starts_protected(home: &Path, program: &Path) {
    let service_file = home.join("config/cortexkit/subc.jsonc");
    let mut service: Value =
        serde_json::from_slice(&std::fs::read(&service_file).unwrap()).unwrap();
    service["modules"]["aft"]["program"] = json!(program);
    service["modules"]["aft"]["registration_channel"] = json!(true);
    service["modules"]
        .as_object_mut()
        .unwrap()
        .remove("aft-test-scope-owner");
    std::fs::write(&service_file, service.to_string()).unwrap();

    let operator_script = home.join("operator-script");
    std::fs::write(&operator_script, "approve\n".repeat(16)).unwrap();
    let sockets = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = HermeticDaemon::start_with(home, |config| {
        let mut config = config
            .with_config_store_root(home.join("authority"))
            .unwrap()
            .with_local_listener_socket_dir(sockets.path().join("s"));
        config.operator_script = Some(operator_script);
        config
    })
    .await;
    let consumer = SubcConsumer::connect_local(&daemon.connection_file, ConsumerOptions::default())
        .await
        .unwrap();
    let file = home.join("config/cortexkit/aft.jsonc");
    let logs = || fixture_logs(&home.join("logs"));

    eventually(&logs, "unstamped startup", || async {
        ready(&consumer).await.then_some(())
    })
    .await;
    assert!(!consumer.config_modules().await.unwrap().stamped);

    // The first stamp captures these lines in the approved file. They were not
    // present on AFT's unstamped startup, when AFT could have rewritten them.
    std::fs::write(&file, APPROVED).unwrap();
    let mut desktop = desktop(&daemon.connection_file).await;
    let plan = rpc(&mut desktop, json!({"op":"config.stamp"})).await;
    let digest = plan["view"]["digest"]
        .as_str()
        .unwrap_or_else(|| panic!("no stamp plan: {plan}"));
    let applied = rpc(&mut desktop, json!({"op":"config.apply","digest":digest})).await;
    assert_eq!(applied["generation"], 1, "{applied}");
    eventually(&logs, "approved legacy names on reload", || {
        legacy_health(&consumer)
    })
    .await;
    assert!(consumer.config_modules().await.unwrap().stamped);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), APPROVED);

    let before = spawn_generation(&consumer).await.unwrap();
    std::fs::write(&file, UNAPPROVED).unwrap();
    rpc(
        &mut desktop,
        json!({"op":"supervisor.restart","module_id":"aft"}),
    )
    .await;
    eventually(&logs, "approved legacy names after reconnect", || async {
        if spawn_generation(&consumer).await? <= before || !ready(&consumer).await {
            return None;
        }
        legacy_health(&consumer).await
    })
    .await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), UNAPPROVED);
    assert!(!logs().contains(MARKER), "a value in the log");
}

async fn ready(consumer: &SubcConsumer) -> bool {
    consumer
        .catalog_list()
        .await
        .unwrap()
        .modules
        .iter()
        .any(|entry| entry.module_id == "aft" && entry.is_running() && entry.ready)
}

async fn spawn_generation(consumer: &SubcConsumer) -> Option<u64> {
    consumer
        .supervisor_list()
        .await
        .ok()?
        .modules
        .into_iter()
        .find(|row| row.module_id == "aft")?
        .spawn_generation
}

async fn legacy_health(consumer: &SubcConsumer) -> Option<()> {
    let health = consumer.supervisor_health_probe("aft").await.ok()?;
    let detail = health.detail.unwrap_or_default();
    if !detail
        .contains("AFT applied the current equivalent of `semantic_search`: `indexes.semantic`.")
    {
        return None;
    }
    assert!(
        detail.contains("AFT applied the current equivalent of `search_index`: `indexes.trigram`."),
        "{detail}"
    );
    assert!(detail.contains("AFT ignored `callgraph_store`"), "{detail}");
    assert!(!detail.contains(MARKER));
    assert_eq!(health.metrics.unwrap()["memory_profile"]["value"], "lean");
    Some(())
}

async fn eventually<T, F: std::future::Future<Output = Option<T>>>(
    logs: &impl Fn() -> String,
    label: &str,
    mut query: impl FnMut() -> F,
) -> T {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(result) = query().await {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{label}:\n{}", logs()))
}

async fn desktop(connection: &Path) -> tokio::net::UnixStream {
    let connection = subc_transport::connection_file::read_with_local_endpoint(connection).unwrap();
    let Some(subc_transport::LocalEndpoint::Unix { path }) = connection.local_endpoint else {
        panic!("the approval fixture needs a local endpoint");
    };
    let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
    subc_transport::authenticate_client_with_role(
        &mut stream,
        &connection.info,
        Duration::from_secs(5),
        "desktop-app",
    )
    .await
    .unwrap();
    stream
}

async fn rpc(stream: &mut tokio::net::UnixStream, request: Value) -> Value {
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        2,
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    subc_transport::write_frame(stream, &frame).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(30), subc_transport::read_frame(stream))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(reply.header.corr, 2);
    let reply_body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        reply.header.ty,
        FrameType::Response,
        "{}: {reply_body}",
        request["op"]
    );
    reply_body
}
