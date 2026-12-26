//! The service refuses the person's settings file while settings protection is
//! off. AFT asks the service about that and then keeps what is right in the file.

use super::*;

struct Case {
    /// The person's settings file before AFT starts.
    file: &'static str,
    /// Checks the file's text after AFT's start against the text before it.
    check: fn(text: &str, before: &str),
    /// The setting that AFT's health report says it leaves out.
    named: Option<&'static str>,
}

const CASES: [Case; 2] = [
    Case {
        // Old names only: AFT renames them and the service takes the file.
        file: r#"{"memory": "lean", "semantic_search": false, "search_index": false}"#,
        check: |text, _| {
            let file: Value = serde_json::from_str(text).unwrap();
            assert_eq!(file["indexes"]["semantic"], false, "{text}");
            assert_eq!(file["memory"], "lean", "{text}");
            assert!(file.get("semantic_search").is_none(), "{text}");
        },
        named: None,
    },
    Case {
        file: r#"{"memory": "lean", "indexes": {"semantic": false}, "my_note": "sample-value"}"#,
        check: |text, before| assert_eq!(text, before),
        named: Some("my_note"),
    },
];

/// The service hashes the program of a module and takes none over 512 MiB. The
/// debug build is larger, so this one leaves out its debug information.
fn small_binary() -> PathBuf {
    let scratch = tempfile::tempdir().unwrap();
    let stripped = scratch.path().join("aft");
    let output = Command::new("objcopy")
        .arg("--strip-debug")
        .arg(aft_binary::source_binary())
        .arg(&stripped)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "objcopy: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = std::fs::read(stripped).unwrap();
    crate::test_helpers::executable_cache::cached_executable_named(&bytes, "aft").unwrap()
}

pub(super) async fn refused_file_counts_while_protection_is_off() {
    let program = small_binary();
    // With a registration channel, AFT inherits its connection to the service.
    // Without one, it connects to the service's TCP port.
    for registration_channel in [true, false] {
        for case in &CASES {
            starts(&program, registration_channel, case).await;
        }
    }
}

async fn starts(program: &Path, registration_channel: bool, case: &Case) {
    let (_temp, home, _project) = hermetic_home();
    let service_file = home.join("config/cortexkit/subc.jsonc");
    let mut service: Value =
        serde_json::from_slice(&std::fs::read(&service_file).unwrap()).unwrap();
    service["modules"]["aft"]["program"] = json!(program);
    service["modules"]["aft"]["registration_channel"] = json!(registration_channel);
    service["modules"]
        .as_object_mut()
        .unwrap()
        .remove("aft-test-scope-owner");
    std::fs::write(&service_file, service.to_string()).unwrap();
    let file = home.join("config/cortexkit/aft.jsonc");
    std::fs::write(&file, case.file).unwrap();

    let authority = home.join("authority");
    // The path of a socket can only be about a hundred bytes long, and the
    // fixture's folder can be longer. Without a socket the service has nothing
    // but its TCP port, where it doesn't see who asks.
    let sockets = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = HermeticDaemon::start_with(&home, |config| {
        config
            .with_config_store_root(authority)
            .unwrap()
            .with_local_listener_socket_dir(sockets.path().join("s"))
    })
    .await;
    let consumer = SubcConsumer::connect_local(&daemon.connection_file, ConsumerOptions::default())
        .await
        .unwrap();
    let logs = || fixture_logs(&home.join("logs"));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !consumer
        .catalog_list()
        .await
        .unwrap()
        .modules
        .iter()
        .any(|module| module.is_running() && module.module_id == "aft" && module.ready)
    {
        if Instant::now() >= deadline {
            let health = consumer.supervisor_health_probe("aft").await;
            panic!("AFT isn't ready: {health:?}\n{}", logs());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The service says that protection is off, and refuses the unchanged file.
    assert!(!consumer.config_modules().await.unwrap().stamped);
    (case.check)(&std::fs::read_to_string(&file).unwrap(), case.file);
    let health = consumer.supervisor_health_probe("aft").await.unwrap();
    let metrics = health.metrics.clone().unwrap();
    assert_eq!(
        metrics["memory_profile"]["value"],
        "lean",
        "the settings that are right count: {health:?}\n{}",
        logs()
    );
    let detail = health.detail.clone().unwrap_or_default();
    assert!(!detail.contains("standard settings"), "{detail}");
    match case.named {
        Some(name) => {
            assert_eq!(metrics["settings"]["file_refused"], true, "{health:?}");
            assert!(detail.contains(&format!(": {name}. ")), "{detail}");
        }
        None => assert!(metrics["settings"]["file_refused"].is_null(), "{health:?}"),
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    while !logs().contains("settings approval is off") {
        assert!(
            Instant::now() < deadline,
            "the watch never told AFT the state:\n{}",
            logs()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!logs().contains("sample-value"), "a value in the log");
}
