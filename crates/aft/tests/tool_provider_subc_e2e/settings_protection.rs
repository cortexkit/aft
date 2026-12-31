//! The service refuses the person's settings file while settings protection is
//! off. AFT asks the service about that and then keeps what is right in the file.

use super::*;

#[cfg(feature = "test-settings-protection")]
#[path = "settings_protection/approved.rs"]
mod approved;
#[cfg(feature = "test-settings-protection")]
pub(super) use approved::approved_old_names_count_without_rewriting;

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

/// The largest program of a module that the service takes.
const PROGRAM_LIMIT: u64 = 512 * 1024 * 1024;

/// The debug build is over [`PROGRAM_LIMIT`], so this one leaves out its debug
/// information and its symbols.
fn small_binary() -> PathBuf {
    let scratch = tempfile::tempdir().unwrap();
    let stripped = scratch.path().join("aft");
    let output = Command::new("objcopy")
        .arg("--strip-all")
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
    let mib = bytes.len() / (1024 * 1024);
    println!("AFT without debug information and symbols: {mib} MiB");
    assert!(
        bytes.len() as u64 <= PROGRAM_LIMIT,
        "the service refuses a program of {mib} MiB"
    );
    crate::test_helpers::executable_cache::cached_executable_named(&bytes, "aft").unwrap()
}

/// Set in the process that runs one case.
const CASE: &str = "AFT_TEST_SETTINGS_PROTECTION_CASE";

pub(super) async fn refused_file_counts_while_protection_is_off() {
    if let Ok(case) = std::env::var(CASE) {
        let (case, registration_channel, home, program): (usize, bool, PathBuf, PathBuf) =
            serde_json::from_str(&case).unwrap();
        return starts(&CASES[case], registration_channel, &home, &program).await;
    }
    let program = small_binary();
    // With a registration channel, AFT inherits its connection to the service.
    // Without one, it connects to the service's TCP port.
    for registration_channel in [true, false] {
        for case in 0..CASES.len() {
            // The embedded service takes the settings folder from the
            // environment, so each case gets a process of its own.
            let (_temp, home, _project) = hermetic_home();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--nocapture", "--exact"])
                .arg("tool_provider_subc_e2e::settings_real_daemon_refused_file_counts_while_protection_is_off")
                .env(CASE, json!([case, registration_channel, home, program]).to_string())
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
                "case {case}, registration channel {registration_channel}:\n{text}"
            );
        }
    }
}

async fn starts(case: &Case, registration_channel: bool, home: &Path, program: &Path) {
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
    let daemon = HermeticDaemon::start_with(home, |config| {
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
