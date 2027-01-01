//! Tool-provider route selection and scoped project I/O through the embedded daemon.
//!
//! The daemon is embedded from the dev-only `subc-daemon` crate. It launches
//! AFT and a test-only scope owner with isolated configuration and storage.
//! The owner registers a workdir; project-free consumers then open scoped
//! routes through daemon admission, which attaches the registered scope's
//! workdir to the route bind AFT receives.
//! AFT keeps compatibility folder fields enabled; an explicit / is a no-project
//! sentinel, never a project spanning the filesystem.
//!
//! Run the opt-in tests with:
//!
//! ```text
//! cargo test -p agent-file-tools --features test-scope-owner --test rest \
//!     tool_provider_subc_e2e -- --ignored --nocapture
//! ```

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use subc_client_rs::{CallError, CallOptions, ConsumerOptions, RouteHandle, SubcConsumer};
use subc_protocol::{BindIdentity, Flags, Frame, FrameType, Priority, RouteTarget};
use subc_transport::{authenticate_client, read_frame, write_frame};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

#[path = "helpers/aft_binary.rs"]
mod aft_binary;
#[path = "helpers/real_daemon_diagnostics.rs"]
mod diagnostics;
#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[path = "tool_provider_subc_e2e/hosted_meaning.rs"]
mod hosted_meaning;
#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[path = "tool_provider_subc_e2e/settings_protection.rs"]
mod settings_protection;

/// An embedded daemon with supervised children, all using fixture-only paths.
/// Aborting its task drops the supervisor and its kill-on-drop children.
struct HermeticDaemon {
    task: tokio::task::JoinHandle<Result<(), subc_daemon::bootstrap::BootstrapError>>,
    connection_file: PathBuf,
}

impl HermeticDaemon {
    async fn start(home: &Path) -> Self {
        Self::start_with(home, |config| config).await
    }

    async fn start_with(
        home: &Path,
        adjust: impl FnOnce(
            subc_daemon::bootstrap::BootstrapConfig,
        ) -> subc_daemon::bootstrap::BootstrapConfig,
    ) -> Self {
        diagnostics::phase("daemon_start");
        diagnostics::install_daemon_trace();
        let connection_file = home.join("runtime/subc-connection.json");
        let config = subc_daemon::bootstrap::BootstrapConfig::new(&connection_file, 0)
            .with_daemon_config_path(home.join("config/cortexkit/subc.jsonc"))
            .expect("isolated daemon config")
            .with_capture_logs_dir(home.join("logs"))
            .with_terminal_journal_path(home.join("terminals.jsonl"));
        let task = tokio::spawn(subc_daemon::bootstrap::run_with_config(adjust(config)));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !connection_file.exists() {
            if task.is_finished() {
                panic!(
                    "embedded daemon exited during startup: {:?}\n{}",
                    task.await,
                    fixture_logs(&home.join("logs"))
                );
            }
            assert!(
                Instant::now() < deadline,
                "embedded daemon did not publish its connection file"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        diagnostics::phase("daemon_connection_published");
        Self {
            task,
            connection_file,
        }
    }
}

#[test]
fn cached_test_daemon_keeps_ckdev_name() {
    let script = b"#!/bin/sh\nprintf '%s\\n' \"$0\"\n";
    let first =
        crate::test_helpers::executable_cache::cached_executable_named(script, "ckdev-subc")
            .unwrap();
    let second =
        crate::test_helpers::executable_cache::cached_executable_named(script, "ckdev-subc")
            .unwrap();
    assert_eq!(first, second);
    assert_eq!(first.file_name(), Some(std::ffi::OsStr::new("ckdev-subc")));
    assert_eq!(first.parent().unwrap().file_name().unwrap().len(), 64);
    let output = Command::new(&first)
        .output()
        .expect("run cached daemon fixture");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        first.to_string_lossy()
    );
}

impl Drop for HermeticDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn stop_session_repeats_are_bounded_by_daemon_tool_route_credit() {
    use subc_protocol::manifest::{Concurrency, IdentityScope, ModuleManifest, ProviderRole};
    use subc_protocol::session::{ModuleControlRequest, ModuleControlResponse};
    use subc_protocol::{ModuleHelloBody, PROTOCOL_VERSION};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    for subdir in ["config/cortexkit", "runtime", "data", "logs"] {
        std::fs::create_dir_all(home.join(subdir)).unwrap();
    }
    std::fs::write(
        home.join("config/cortexkit/subc.jsonc"),
        json!({
            "version":1,"storage":{"backend":"sqlite","data_home":home.join("data")},"modules":{}
        })
        .to_string(),
    )
    .unwrap();
    let daemon = HermeticDaemon::start(home).await;
    let info = subc_transport::read_for_client(&daemon.connection_file).unwrap();
    let endpoint = &info.endpoints[0];
    let connect = || async {
        let mut socket = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
            .await
            .unwrap();
        authenticate_client(&mut socket, &info, Duration::from_secs(5))
            .await
            .unwrap();
        socket
    };
    async fn receive(socket: &mut TcpStream) -> Frame {
        tokio::time::timeout(Duration::from_secs(5), read_frame(socket))
            .await
            .expect("daemon delivered the expected frame")
            .unwrap()
            .unwrap()
    }
    let flags = Flags::new(false, Priority::Interactive, false);
    let frame = |ty, channel, epoch, corr, body: Value| {
        Frame::build(
            ty,
            flags,
            channel,
            epoch,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap()
    };
    let mut module = connect().await;
    let mut manifest = ModuleManifest::builder("credit-fixture", "0.0.0")
        .provides(vec![ProviderRole::ToolProvider {
            tools: Vec::new(),
            identity_scope: vec![IdentityScope::Session],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        }])
        .build();
    manifest.ready = Some(true);
    write_frame(
        &mut module,
        &frame(
            FrameType::Hello,
            0,
            0,
            1,
            json!(ModuleHelloBody {
                manifest,
                protocol_ver: PROTOCOL_VERSION,
                control_ops: None,
                launch_nonce: None,
                module_capabilities: None,
                resume_token: None,
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(receive(&mut module).await.header.ty, FrameType::HelloAck);

    let mut client = connect().await;
    write_frame(
        &mut client,
        &frame(
            FrameType::Request,
            0,
            0,
            1,
            json!({
                "op":"route.open","target":{"kind":"tool_provider","module_id":"credit-fixture"},
                "identity":{"harness":"runner","session":"credit-fixture"},"busy_refusals":true
            }),
        ),
    )
    .await
    .unwrap();
    let bind = receive(&mut module).await;
    let ModuleControlRequest::RouteBind {
        route_channel,
        epoch,
        ..
    } = serde_json::from_slice(&bind.body).unwrap()
    else {
        panic!("expected a route bind")
    };
    write_frame(
        &mut module,
        &frame(
            FrameType::Response,
            0,
            0,
            bind.header.corr,
            json!(ModuleControlResponse::RouteBindAck {}),
        ),
    )
    .await
    .unwrap();
    let reply = receive(&mut client).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{reply:?}");
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    let channel = body["route_channel"].as_u64().unwrap() as u16;
    let client_epoch = body["route_epoch"].as_u64().unwrap() as u32;
    assert_eq!(body["request_window"], 32, "{body}");

    let request = |corr| {
        frame(
            FrameType::Request,
            channel,
            client_epoch,
            corr,
            json!({
                "name":"tool.stop_session", "arguments":{"request_id":"duplicate"}
            }),
        )
    };
    for corr in 1..=32 {
        write_frame(&mut client, &request(corr)).await.unwrap();
        assert_eq!(receive(&mut module).await.header.corr, corr);
    }
    write_frame(&mut client, &request(33)).await.unwrap();
    let busy = receive(&mut client).await;
    let body: Value = serde_json::from_slice(&busy.body).unwrap();
    assert_eq!(busy.header.corr, 33);
    assert_eq!(body["code"], "route_busy", "{body}");
    assert_eq!(body["detail"]["request_in_flight"], 32, "{body}");

    write_frame(
        &mut module,
        &frame(
            FrameType::Response,
            route_channel,
            epoch,
            1,
            json!({"items":[]}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(receive(&mut client).await.header.corr, 1);
    write_frame(&mut client, &request(34)).await.unwrap();
    assert_eq!(receive(&mut module).await.header.corr, 34);
}

fn hermetic_home() -> (tempfile::TempDir, PathBuf, PathBuf) {
    // The CI runner owns cleanup while it retains logs for its failure report.
    let temp = tempfile::Builder::new()
        .disable_cleanup(diagnostics::enabled())
        .tempdir()
        .unwrap();
    let home = std::fs::canonicalize(temp.path()).unwrap();
    for dir in [
        "runtime",
        "config/cortexkit",
        "data",
        "state",
        "cache",
        "tmp",
        "home",
        "project/.cortexkit",
    ] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    let module_env = json!({
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "HOME": home.join("home"),
        "XDG_RUNTIME_DIR": home.join("runtime"),
        "XDG_CONFIG_HOME": home.join("config"),
        "XDG_DATA_HOME": home.join("data"),
        "XDG_STATE_HOME": home.join("state"),
        "XDG_CACHE_HOME": home.join("cache"),
        "AFT_STORAGE_DIR": home.join("data/aft"),
        "TMPDIR": home.join("tmp"),
    });
    diagnostics::phase("image_deploy_start");
    let image = aft_binary::aft_binary();
    diagnostics::phase("image_deploy_done");
    std::fs::write(
        home.join("config/cortexkit/subc.jsonc"),
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "storage": {"backend": "sqlite", "data_home": home.join("data")},
            "modules": {"aft": {
                "program": image,
                "args": [],
                "enabled": true,
                "env": module_env,
            }, "aft-test-scope-owner": {
                "program": option_env!("CARGO_BIN_EXE_aft-test-scope-owner")
                    .unwrap_or_else(|| panic!("build the test with --features test-scope-owner")),
                "args": [],
                "enabled": true,
                "env": module_env,
            }},
        }))
        .unwrap(),
    )
    .unwrap();
    // Keep the module light: nothing here needs an index.
    let quiet = json!({
        "indexes": { "trigram": false, "semantic": false, "callgraph": false },
        "disabled_tools": [],
    });
    std::fs::write(
        home.join("config/cortexkit/aft.jsonc"),
        serde_json::to_vec(&quiet).unwrap(),
    )
    .unwrap();
    let project = home.join("project");
    std::fs::write(
        project.join(".cortexkit/aft.jsonc"),
        serde_json::to_vec(&quiet).unwrap(),
    )
    .unwrap();
    std::fs::write(project.join("seed.txt"), "seed line one\nseed line two\n").unwrap();
    (temp, home, project)
}

fn options(role_versions: Option<&[(&str, &str)]>) -> CallOptions {
    CallOptions {
        timeout: Duration::from_secs(60),
        route_retry_deadline: Duration::from_secs(60),
        role_versions: role_versions.map(|pairs| {
            pairs
                .iter()
                .map(|(role, version)| (role.to_string(), version.to_string()))
                .collect::<BTreeMap<_, _>>()
        }),
        ..CallOptions::default()
    }
}

fn fixture_logs(directory: &Path) -> String {
    let mut logs = String::new();
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                logs.push_str(&fixture_logs(&path));
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                logs.push_str(&format!("{}:\n{text}\n", path.display()));
            }
        }
    }
    logs
}

/// Poll until `path` holds complete JSON, tolerating a partial write in progress.
///
/// Result files used to be written directly, so a reader that only checked `exists()`
/// could open the target while bytes were still in flight. They are now published
/// atomically (sibling temp file then rename); keep polling until the file parses
/// anyway, so a partial file retries instead of panicking, and a timeout reports
/// the last read or parse error with the fixture logs.
#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
async fn wait_for_json_result(path: &Path, home: &Path, context: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last_error: Option<String> = None;
    loop {
        match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => return value,
                Err(error) => {
                    last_error.replace(format!(
                        "parse {} ({} bytes): {error}",
                        path.display(),
                        bytes.len()
                    ));
                }
            },
            Err(error) => {
                last_error.replace(format!("read {}: {error}", path.display()));
            }
        }
        assert!(
            Instant::now() < deadline,
            "{context}:\nlast error: {}\n{}\n{}",
            last_error.as_deref().unwrap_or("file never appeared"),
            fixture_logs(&home.join("logs")),
            std::fs::read_to_string(home.join("runner-transport.log")).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(all(
    target_os = "linux",
    feature = "test-scope-owner",
    feature = "test-timing-hooks"
))]
#[tokio::test]
#[ignore = "runs a real daemon with supervised AFT and scope-owner processes"]
async fn scope_watch_real_daemon_confirms_end_after_route_close_without_polling() {
    scope_watch_daemon_case(true).await;
}

#[cfg(all(
    target_os = "linux",
    feature = "test-scope-owner",
    feature = "test-timing-hooks"
))]
#[tokio::test]
#[ignore = "requires the pinned v0.21.3 archive via AFT_TEST_SUBC_CORE_BINARY"]
async fn scope_watch_pinned_daemon_keeps_polling_and_confirms_end() {
    scope_watch_daemon_case(false).await;
}

#[cfg(all(
    target_os = "linux",
    feature = "test-scope-owner",
    feature = "test-timing-hooks"
))]
async fn scope_watch_daemon_case(expect_watch: bool) {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use subc_client_rs::CloseRouteOptions;
    struct ChildDaemon(std::process::Child);
    impl Drop for ChildDaemon {
        fn drop(&mut self) {
            unsafe {
                libc::kill(-(self.0.id() as i32), libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
    fn record(directory: &Path) -> Option<Value> {
        for entry in std::fs::read_dir(directory).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(record) = record(&path) {
                    return Some(record);
                }
            } else if path.file_name().and_then(|name| name.to_str()) == Some("metadata.json") {
                if let Ok(bytes) = std::fs::read(path) {
                    if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                        if value["session_id"] == "scope-watch-daemon" {
                            return Some(value);
                        }
                    }
                }
            }
        }
        None
    }
    async fn health_at(path: &Path, expected: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(bytes) = std::fs::read(path) {
                if let Ok(health) = serde_json::from_slice::<Value>(&bytes) {
                    if expected(&health) {
                        return health;
                    }
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "scope lifecycle health did not reach the expected state: {:?}",
                std::fs::read_to_string(path)
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    async fn start_pinned_daemon(home: &Path, connection: &Path) -> ChildDaemon {
        let binary = std::env::var_os("AFT_TEST_SUBC_CORE_BINARY")
            .expect("provide AFT_TEST_SUBC_CORE_BINARY");
        let binary = crate::test_helpers::executable_cache::cached_executable_named(
            &std::fs::read(binary).unwrap(),
            "ckdev-subc",
        )
        .unwrap();
        let mut daemon = ChildDaemon(
            Command::new(binary)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", home.join("home"))
                .env("XDG_RUNTIME_DIR", home.join("runtime"))
                .env("XDG_CONFIG_HOME", home.join("config"))
                .env("XDG_DATA_HOME", home.join("data"))
                .env("XDG_STATE_HOME", home.join("state"))
                .env("XDG_CACHE_HOME", home.join("cache"))
                .env("TMPDIR", home.join("tmp"))
                .env("SUBC_PORT", "0")
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(
                    std::fs::File::create(home.join("daemon.stderr")).unwrap(),
                ))
                .spawn()
                .expect("start isolated fixture daemon"),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !connection.exists() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited: {}",
                fixture_logs(home)
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "daemon startup deadline: {}",
                fixture_logs(home)
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        daemon
    }
    let (_temp, home, project) = hermetic_home();
    let health_file = home.join("watch-health.json");
    let config_path = home.join("config/cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["port"] = json!(0);
    config["modules"]["aft"]["env"]["AFT_TEST_SCOPE_POLL_MS"] = json!("100");
    config["modules"]["aft"]["env"]["AFT_TEST_SCOPE_WATCH_HEALTH_FILE"] = json!(health_file);
    config["modules"]["aft-test-scope-owner"]["env"]["AFT_TEST_SCOPE_WATCH_END"] = json!("1");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let connection = home.join("runtime/subc-connection.json");
    let _embedded_daemon;
    let _pinned_daemon;
    if expect_watch {
        _embedded_daemon = HermeticDaemon::start(&home).await;
    } else {
        _pinned_daemon = start_pinned_daemon(&home, &connection).await;
    }
    let consumer = SubcConsumer::connect(&connection, ConsumerOptions::default())
        .await
        .unwrap();
    if !expect_watch {
        assert_eq!(
            consumer
                .server_describe()
                .await
                .unwrap()
                .build_git_sha
                .as_deref(),
            Some("b86f6d159cd7286e5edd3baa9b9671cdd9d73f7a")
        );
    }
    let route = open(
        &consumer,
        &project,
        "scope-watch-daemon",
        Some(&[("tool-provider", "v1")]),
    )
    .await
    .unwrap();
    // PTY launches hand back a task id even to a direct consumer, leaving a
    // running task to monitor after the consumer closes its route.
    let reply = request(&consumer, &route, json!({"name":"bash", "arguments":{"command":"sleep 120", "description":"Keep the scoped terminal active", "background":true, "pty":true, "timeout":150000}})).await
        .unwrap_or_else(|error| panic!("background bash request: {error}; fixture logs:\n{}", fixture_logs(&home)));
    let reply: Value = serde_json::from_slice(&reply).unwrap();
    assert_ne!(reply["isError"], true, "bash launch refused: {reply}");
    // A live watch snapshot already establishes liveness, so there is no
    // initial describe. An Ended event is not proof on its own: confirm it
    // with one describe before allowing cleanup to kill the task.
    let initial = health_at(&health_file, |health| {
        if expect_watch {
            health["descriptions"] == 0 && health["watched"] == 1 && health["polled"] == 0
        } else {
            health["opens"] == 0
                && health["polled"] == 1
                && health["fallbacks"].as_u64().unwrap_or(0) >= 1
        }
    })
    .await;
    let initial_descriptions = initial["descriptions"].as_u64().unwrap();
    if !expect_watch {
        assert!(initial["fallbacks"].as_u64().unwrap() >= 1);
    }
    consumer
        .close_handle(&route, CloseRouteOptions::default())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5500)).await;
    let before_end = health_at(&health_file, |health| {
        if expect_watch {
            health["descriptions"] == 0 && health["watched"] == 1
        } else {
            health["opens"] == 0
                && health["polled"] == 1
                && health["descriptions"].as_u64().unwrap_or(0) > initial_descriptions
        }
    })
    .await;
    let before_end_descriptions = before_end["descriptions"].as_u64().unwrap();
    if expect_watch {
        assert_eq!(
            before_end_descriptions, 0,
            "route close and 55 fallback intervals must not poll a healthy watch"
        );
    }
    assert_eq!(
        record(&home).expect("background task metadata")["status"],
        "running"
    );
    std::fs::write(home.join("scope-owner.end"), b"end").unwrap();
    let final_health = health_at(&health_file, |health| {
        health["watched"] == 0
            && health["polled"] == 0
            && if expect_watch {
                health["descriptions"] == 1
            } else {
                health["descriptions"].as_u64().unwrap_or(0) > before_end_descriptions
            }
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let task = record(&home).expect("background task metadata");
        if task["status"] == "killed" {
            assert_eq!(task["status_reason"], "scope_revoked");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "confirmed scope did not kill its task: {task}; {}",
            fixture_logs(&home)
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if expect_watch {
        assert_eq!(final_health["descriptions"], 1);
        println!("real daemon scope.watch: no initial describe; 0 describes across route close and 55 fallback intervals; 1 confirming describe for the end; killed (scope revoked)");
    } else {
        println!("pinned daemon scope.watch fallback: initial describes={initial_descriptions}; describes after route close and 55 intervals={before_end_descriptions}; after confirmed end={}; watches opened=0; killed (scope revoked)", final_health["descriptions"]);
    }
    consumer.close().await;
}

async fn wait_for_scope_owner(project: &Path) {
    let ready = project.parent().unwrap().join("scope-owner.ready");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "test scope owner did not register its workdir:\n{}",
            fixture_logs(&project.parent().unwrap().join("logs"))
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    diagnostics::phase("scope_owner_ready");
}

async fn wait_for_aft_ready(consumer: &SubcConsumer) {
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
    let mut last_state = "no catalog response";
    let ready = tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let catalog = consumer.catalog_list().await.unwrap_or_else(|error| {
                panic!("cannot read daemon catalog (last AFT state: {last_state}): {error}");
            });
            last_state = match catalog
                .modules
                .iter()
                .find(|module| module.is_running() && module.module_id == "aft")
            {
                Some(module) if module.ready => return,
                Some(_) => "registered but not ready",
                None => "not registered",
            };
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(
        ready.is_ok(),
        "AFT was not ready for routes within {STARTUP_TIMEOUT:?} (last catalog state: {last_state})"
    );
}

async fn open(
    consumer: &SubcConsumer,
    project: &Path,
    session: &str,
    role_versions: Option<&[(&str, &str)]>,
) -> Result<RouteHandle, CallError> {
    open_with_harness(
        consumer,
        project,
        "e2e-project",
        "runner",
        session,
        role_versions,
    )
    .await
}

async fn open_with_harness(
    consumer: &SubcConsumer,
    project: &Path,
    scope_id: &str,
    harness: &str,
    session: &str,
    role_versions: Option<&[(&str, &str)]>,
) -> Result<RouteHandle, CallError> {
    wait_for_scope_owner(project).await;
    // On slow runners AFT can spend the route retry budget copying its debug
    // executable at startup. Wait for the daemon to report AFT ready first.
    wait_for_aft_ready(consumer).await;
    let scope = subc_protocol::scope::ScopeSelector::new(
        subc_protocol::Principal::Reserved {
            module_id: "aft-test-scope-owner".into(),
        },
        scope_id,
        Some(1),
    );
    consumer
        .open_route_scoped(
            RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            BindIdentity::new(harness, session),
            scope,
            options(role_versions),
        )
        .await
}

async fn request(
    consumer: &SubcConsumer,
    route: &RouteHandle,
    mut body: Value,
) -> Result<Vec<u8>, CallError> {
    // Scoped tool calls name their catalog preset; provider metadata does not.
    if body
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| name != "tool.catalog")
    {
        body.as_object_mut()
            .unwrap()
            .entry("preset")
            .or_insert(json!("head"));
    }
    consumer
        .request(route, serde_json::to_vec(&body).unwrap(), options(None))
        .await
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[tokio::test]
#[ignore = "opt-in real-daemon settings test; Linux only, needs test-scope-owner"]
async fn settings_real_daemon_refused_file_counts_while_protection_is_off() {
    settings_protection::refused_file_counts_while_protection_is_off().await;
}

#[cfg(all(
    target_os = "linux",
    feature = "test-scope-owner",
    feature = "test-settings-protection"
))]
#[tokio::test]
#[ignore = "opt-in real-daemon settings test; run scripts/ci-real-daemon-tests.sh"]
async fn settings_real_daemon_approved_old_names_count_without_rewriting() {
    settings_protection::approved_old_names_count_without_rewriting().await;
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[tokio::test]
#[ignore = "opt-in real-daemon index test; needs test-scope-owner"]
async fn hosted_meaning_serves_daemon_head_routes() {
    for harness in ["runner", "opencode2", "claude-code", "antigravity"] {
        hosted_meaning::check_route(harness, false).await;
    }
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[tokio::test]
#[ignore = "opt-in real-daemon index test; needs test-scope-owner"]
async fn hosted_meaning_stays_off_with_only_a_worker_route() {
    hosted_meaning::check_route("runner", true).await;
}

fn refusal_code(error: &CallError) -> Option<String> {
    error
        .code()
        .map(str::to_string)
        .or_else(|| error.route_open_refusal().map(|body| body.code.clone()))
}

/// Compare model-only replies as sent. Plugin replies additionally carry an
/// internal request id; normalize only that id, checking its route channel.
fn without_request_id(reply: &[u8], channel: u16) -> String {
    let text = String::from_utf8(reply.to_vec()).expect("reply is UTF-8");
    let body: Value = serde_json::from_str(&text).unwrap();
    assert!(body["content"].is_array(), "{text}");
    assert!(body["isError"].is_boolean(), "{text}");
    let Some(structured) = body.get("structuredContent") else {
        return text;
    };
    let id = structured["id"]
        .as_str()
        .expect("plugin reply carries a request id")
        .to_string();
    assert!(
        id.starts_with(&format!("subc-{channel}-")),
        "{id} names route channel {channel}",
    );
    let quoted = format!("\"{id}\"");
    assert_eq!(text.matches(&quoted).count(), 1, "{text}");
    text.replace(&quoted, "\"<request-id>\"")
}

#[test]
fn legacy_reply_comparison_preserves_model_only_bytes() {
    let reply = br#"{ "content":[{"type":"text","text":"seed.txt"}], "isError":false }"#;
    assert_eq!(without_request_id(reply, 7).as_bytes(), reply);
}

#[test]
fn legacy_reply_comparison_normalizes_only_the_plugin_request_id() {
    let reply = br#"{"content":[{"type":"text","text":"seed.txt"}],"isError":false,"structuredContent":{"id":"subc-7-42","success":true,"text":"seed.txt"}}"#;
    assert_eq!(
        without_request_id(reply, 7),
        r#"{"content":[{"type":"text","text":"seed.txt"}],"isError":false,"structuredContent":{"id":"<request-id>","success":true,"text":"seed.txt"}}"#
    );
}

#[test]
#[should_panic(expected = "names route channel")]
fn legacy_reply_comparison_rejects_a_plugin_id_from_another_route() {
    without_request_id(
        br#"{"content":[],"isError":false,"structuredContent":{"id":"subc-8-42"}}"#,
        7,
    );
}

#[tokio::test]
#[ignore = "opt-in daemon 0.39 integration; run with --features test-scope-owner"]
async fn tool_provider_subc_e2e_role_versions_select_v1_and_leave_legacy_routes_unchanged() {
    let (_temp, home, project) = hermetic_home();
    let daemon = HermeticDaemon::start(&home).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, ConsumerOptions::default())
        .await
        .expect("connect to the hermetic daemon");

    // v1 route: the catalog is served, with system text naming its tools.
    let v1 = open(
        &consumer,
        &project,
        "e2e-v1",
        Some(&[("tool-provider", "v1")]),
    )
    .await
    .expect("open a tool-provider v1 route");
    let catalog: Value = serde_json::from_slice(
        &request(
            &consumer,
            &v1,
            json!({"name": "tool.catalog", "arguments": {"system_text": {"preset": "broca", "params": {"worker": false}}}}),
        )
        .await
        .expect("tool.catalog on the v1 route"),
    )
    .unwrap();
    let mut names: Vec<String> = catalog["tools"]
        .as_array()
        .expect("catalog tools")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.iter().any(|name| name == "read"), "{names:?}");
    assert!(names.iter().any(|name| name == "patch"), "{names:?}");
    assert!(
        !names
            .iter()
            .any(|name| name == "status" || name == "apply_patch"),
        "{names:?}"
    );
    names.sort();
    assert_eq!(catalog["system_text"]["tool_names"], json!(names));
    assert!(catalog["catalog_digest"]
        .as_str()
        .is_some_and(|d| !d.is_empty()));

    // The v1 grammar runs: a plain call succeeds, and a tool that changes files
    // refuses an argument outside the served schema before anything runs.
    let glob = request(
        &consumer,
        &v1,
        json!({"name": "glob", "arguments": {"pattern":"*"}}),
    )
    .await
    .expect("v1 glob call");
    assert!(!glob.is_empty());
    let refused = request(
        &consumer,
        &v1,
        json!({"name": "write", "arguments": {"path":"a", "content":"x", "not_served": true}}),
    )
    .await
    .expect_err("v1 admission refuses an unserved argument");
    assert_eq!(refusal_code(&refused).as_deref(), Some("invalid_request"));
    let status = request(&consumer, &v1, json!({"name":"status", "arguments":{}}))
        .await
        .expect_err("status is not an agent tool on v1 routes");
    assert_eq!(refusal_code(&status).as_deref(), Some("unknown_tool"));

    // Legacy routes: no role versions, and a declaration for some other role.
    let legacy = open(&consumer, &project, "e2e-legacy", None)
        .await
        .expect("open a legacy route");
    let unknown_op = request(
        &consumer,
        &legacy,
        json!({"op": "example.not_served", "params": {}}),
    )
    .await
    .expect_err("an operation the provider does not serve returns an error frame");
    assert_eq!(refusal_code(&unknown_op).as_deref(), Some("unknown_op"));
    let other_role = open(
        &consumer,
        &project,
        "e2e-legacy",
        Some(&[("other-role", "v1")]),
    )
    .await
    .expect("open a route declaring only another role");
    assert_ne!(
        (legacy.channel, legacy.epoch),
        (other_role.channel, other_role.epoch),
        "routes differing only in role versions are separate routes"
    );
    for route in [&legacy, &other_role] {
        // The legacy grammar tolerates extra plugin arguments ...
        request(
            &consumer,
            route,
            json!({"name": "status", "arguments": {"not_served": true}}),
        )
        .await
        .expect("a legacy route keeps the plugin grammar");
        // ... and never admits the v1 call operation.
        let refused = request(
            &consumer,
            route,
            json!({"op": "tool.call", "name": "status", "arguments": {}}),
        )
        .await
        .expect_err("tool.call is refused on a legacy route");
        assert_eq!(
            refusal_code(&refused).as_deref(),
            Some("unsupported_operation")
        );
    }
    // An ordinary plugin call returns the same bytes on both legacy routes,
    // apart from the request id AFT mints from each route's channel.
    let glob = json!({"name": "glob", "arguments": {"pattern": "*.txt"}});
    let legacy_bytes = request(&consumer, &legacy, glob.clone())
        .await
        .expect("legacy glob");
    let other_role_bytes = request(&consumer, &other_role, glob)
        .await
        .expect("glob on the other-role route");
    assert_eq!(
        without_request_id(&legacy_bytes, legacy.channel),
        without_request_id(&other_role_bytes, other_role.channel)
    );
    assert!(String::from_utf8_lossy(&legacy_bytes).contains("seed.txt"));

    // A tool-provider version AFT does not serve refuses the route.
    let unsupported = open(
        &consumer,
        &project,
        "e2e-v2",
        Some(&[("tool-provider", "v2")]),
    )
    .await
    .expect_err("an unserved tool-provider version refuses the route");
    let refusal = unsupported
        .route_open_refusal()
        .unwrap_or_else(|| panic!("the daemon relays AFT's bind refusal: {unsupported:?}"));
    assert_eq!(refusal.code, "unsupported_role_version");
    assert_eq!(
        refusal.detail.as_ref().map(|detail| &detail["versions"]),
        Some(&json!(["v1"]))
    );

    eprintln!(
        "v1 catalog: {} tools, digest {}; legacy glob bytes identical ({} bytes)",
        names.len(),
        catalog["catalog_digest"],
        legacy_bytes.len()
    );
    drop(consumer);
    drop(daemon);
}

#[tokio::test]
#[ignore = "opt-in daemon 0.39 integration; run with --features test-scope-owner"]
async fn tool_provider_subc_e2e_scope_workdir_compatibility_bind_serves_files() {
    let (_temp, home, project) = hermetic_home();
    let daemon = HermeticDaemon::start(&home).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, ConsumerOptions::default())
        .await
        .expect("connect embedded daemon 0.39");
    let route = open(
        &consumer,
        &project,
        "project-free-e2e",
        Some(&[("tool-provider", "v1")]),
    )
    .await
    .expect("open project-free scoped route");
    for (name, arguments) in [
        ("read", json!({"path":"seed.txt"})),
        ("grep", json!({"pattern":"seed line one", "path":"."})),
    ] {
        let bytes = request(
            &consumer,
            &route,
            json!({"name":name, "arguments":arguments}),
        )
        .await
        .unwrap_or_else(|error| panic!("scoped {name}: {error}"));
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_ne!(reply["isError"], true, "{reply}");
        assert!(
            String::from_utf8_lossy(&bytes).contains("seed line one"),
            "{reply}"
        );
        if name == "grep" {
            assert!(
                String::from_utf8_lossy(&bytes).contains("seed.txt"),
                "{reply}"
            );
        }
    }
    consumer.close().await;
    drop(daemon);
}

async fn legacy_rpc(
    stream: &mut TcpStream,
    channel: u16,
    epoch: u32,
    corr: u64,
    body: Value,
) -> Frame {
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        channel,
        epoch,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    write_frame(stream, &frame).await.unwrap();
    stream.flush().await.unwrap();
    loop {
        let reply = tokio::time::timeout(Duration::from_secs(60), read_frame(stream))
            .await
            .unwrap()
            .unwrap()
            .expect("legacy client connection closed");
        if reply.header.ty == FrameType::Push {
            continue;
        }
        assert_eq!((reply.header.channel, reply.header.corr), (channel, corr));
        return reply;
    }
}

async fn open_legacy_root(
    connection_file: &Path,
    root: &Path,
    scope: Option<Value>,
) -> (TcpStream, u16, u32) {
    let info = subc_transport::read_for_client(connection_file).unwrap();
    let endpoint = info.endpoints.first().unwrap();
    let mut stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .unwrap();
    stream.set_nodelay(true).unwrap();
    authenticate_client(&mut stream, &info, Duration::from_secs(5))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        // The legacy root is raw JSON because protocol 0.34's BindIdentity no
        // longer has a project field, while older consumers still send it.
        let mut request = json!({
            "op":"route.open",
            "target":{"kind":"tool_provider", "module_id":"aft"},
            "identity":{"harness":"opencode", "session":"unscoped-legacy-e2e", "project_root":root},
        });
        if let Some(scope) = &scope {
            request["scope"] = scope.clone();
        }
        let reply = legacy_rpc(&mut stream, 0, 0, 1, request).await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        if reply.header.ty == FrameType::Response {
            return (
                stream,
                u16::try_from(body["route_channel"].as_u64().unwrap()).unwrap(),
                u32::try_from(body["route_epoch"].as_u64().unwrap()).unwrap(),
            );
        }
        let code = body["code"].as_str().unwrap_or_default();
        assert!(
            subc_protocol::error_codes::is_retryable_route_open(code)
                && tokio::time::Instant::now() < deadline,
            "legacy route open: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn legacy_root_case(no_project: bool, scoped_without_workdir: bool) {
    let (_temp, home, project) = hermetic_home();
    let daemon = HermeticDaemon::start(&home).await;
    let root = if no_project {
        Path::new("/")
    } else {
        project.as_path()
    };
    let scope = if scoped_without_workdir {
        wait_for_scope_owner(&project).await;
        Some(json!({
            "owner":{"kind":"reserved", "module_id":"aft-test-scope-owner"},
            "ref":"e2e-no-workdir", "scope_epoch":1,
        }))
    } else {
        None
    };
    let (mut stream, channel, epoch) = open_legacy_root(&daemon.connection_file, root, scope).await;
    for (corr, name, arguments) in [
        (2, "read", json!({"path":project.join("seed.txt")})),
        (
            3,
            "grep",
            json!({"pattern":"seed line one", "path":project}),
        ),
    ] {
        let reply = legacy_rpc(
            &mut stream,
            channel,
            epoch,
            corr,
            json!({"name":name, "preset":"head", "arguments":arguments}),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        if no_project {
            assert_eq!(reply.header.ty, FrameType::Error, "{body}");
            assert_eq!(body["code"], "project_required");
            assert_eq!(
                body["message"].as_str().unwrap().as_bytes(),
                b"This connection has no project folder, so AFT cannot run project tools on it."
            );
            assert_eq!(body["detail"]["cause"], "filesystem_root");
            assert_eq!(body["detail"]["source"], "legacy_bind");
            assert_eq!(body["detail"]["folder"], "/");
        } else {
            assert_eq!(reply.header.ty, FrameType::Response, "{body}");
            assert_ne!(body["isError"], true, "{body}");
            assert!(
                String::from_utf8_lossy(&reply.body).contains("seed line one"),
                "{body}"
            );
            if name == "grep" {
                assert!(
                    String::from_utf8_lossy(&reply.body).contains("seed.txt"),
                    "{body}"
                );
            }
        }
    }
    let catalog = legacy_rpc(&mut stream, channel, epoch, 4, json!({"op":"tool.catalog"})).await;
    assert_eq!(catalog.header.ty, FrameType::Response);
    let body: Value = serde_json::from_slice(&catalog.body).unwrap();
    assert!(body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty()));
    // Views are per tool version, so they answer whether or not the route has a
    // project folder.
    let shipped: Value =
        serde_json::from_str(include_str!("fixtures/tool_views/shipped-v1.json")).unwrap();
    let pins: Vec<_> = shipped.as_object().unwrap().keys().cloned().collect();
    let views = legacy_rpc(
        &mut stream,
        channel,
        epoch,
        5,
        json!({"op":"tool.views", "pins":pins}),
    )
    .await;
    let body: Value = serde_json::from_slice(&views.body).unwrap();
    assert_eq!(views.header.ty, FrameType::Response, "{body}");
    for pin in &pins {
        assert!(body["views"][pin].is_object(), "{pin}: {body}");
    }
    drop(stream);
    drop(daemon);
}

#[tokio::test]
#[ignore = "opt-in daemon 0.39 integration; run with --features test-scope-owner"]
async fn tool_provider_subc_e2e_unscoped_legacy_root_serves_files() {
    legacy_root_case(false, false).await;
}

#[tokio::test]
#[ignore = "opt-in daemon 0.39 integration; run with --features test-scope-owner"]
async fn tool_provider_subc_e2e_unscoped_slash_refuses_files_but_serves_catalog() {
    legacy_root_case(true, false).await;
}

#[tokio::test]
#[ignore = "opt-in daemon 0.39 integration; run with --features test-scope-owner"]
async fn tool_provider_subc_e2e_scope_without_workdir_uses_filled_legacy_root() {
    legacy_root_case(false, true).await;
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
fn notice_fixture_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
fn assert_ordered_completion_expiry(params: &Value, fixture_started_at: u64) {
    let expires_at = params["expires_at_ms"]
        .as_u64()
        .expect("ordered completion expiry");
    const SEVEN_DAYS: u64 = 7 * 86_400_000;
    assert!(
        (fixture_started_at + SEVEN_DAYS..=notice_fixture_now_ms() + SEVEN_DAYS)
            .contains(&expires_at),
        "a notice expires seven days after it is offered: {params}"
    );
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[tokio::test]
#[ignore = "opt-in real-daemon runner transport; Linux only, needs test-scope-owner"]
async fn runner_notice_real_daemon_scoped_carrier_authority() {
    let fixture_started_at = notice_fixture_now_ms();
    let (_temp, home, _project) = hermetic_home();
    let config_path = home.join("config/cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    let helper = option_env!("CARGO_BIN_EXE_aft-test-scope-owner").unwrap();
    let mut module = config["modules"]["aft-test-scope-owner"].clone();
    module["program"] = json!(helper);
    module["env"]["AFT_TEST_RUNNER_NOTICE"] = json!("1");
    module["env"]["AFT_TEST_CONNECTION"] = json!(home.join("runtime/subc-connection.json"));
    for id in ["aft", "aft-test-scope-owner", "broca"] {
        config["modules"][id] = module.clone();
    }
    std::fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let _daemon = HermeticDaemon::start(&home).await;
    let result_path = home.join("runner-outcomes.json");
    let result = wait_for_json_result(&result_path, &home, "runner transport timed out").await;
    for name in ["denied", "denied_again"] {
        assert_eq!(result[name]["outcome"], "final", "{result}");
        assert_eq!(result[name]["class"], "RouteOpen", "{result}");
        assert_eq!(
            result[name]["code"], "scope_not_carrier",
            "real daemon must enforce carrier authority: {result}"
        );
    }
    assert_eq!(result["allowed"]["outcome"], "accepted", "{result}");
    let invalid_members = result["allowed"]["invalid_members"].as_array().unwrap();
    assert_eq!(invalid_members.len(), 5, "{result}");
    for (refusal, field) in invalid_members.iter().zip([
        "dedupe_key",
        "dedupe_key",
        "expires_at_ms",
        "expires_at_ms",
        "dedupe_key",
    ]) {
        assert_eq!(refusal["error"]["code"], "invalid_params", "{refusal}");
        assert_eq!(refusal["error"]["detail"]["field"], field, "{refusal}");
    }
    let received = std::fs::read_to_string(home.join("runner-received.jsonl")).unwrap();
    assert_eq!(
        received.lines().count(),
        1,
        "runner must receive exactly one send: {received}"
    );
    let record: Value = serde_json::from_str(received.lines().next().unwrap()).unwrap();
    assert_eq!(record["harness"], "broca");
    let body = &record["request"];
    assert_eq!(body["method"], "session.send");
    assert_eq!(body["params"]["send_id"], "aft:bash:notice-allowed");
    assert_eq!(body["params"]["notice"], true);
    assert_eq!(body["params"]["dedupe_key"], "aft:bash-task:notice-allowed");
    assert_ordered_completion_expiry(&body["params"], fixture_started_at);
    let log = std::fs::read_to_string(home.join("runner-transport.log")).unwrap();
    let refusals: Vec<_> = log
        .lines()
        .filter(|line| line.starts_with("ERROR runner notice route refused:"))
        .collect();
    assert_eq!(
        refusals.len(),
        1,
        "terminal route refusal is logged once per session: {log}"
    );
    for field in [
        "code=scope_not_carrier",
        "module=broca",
        "scope=notice-denied",
    ] {
        assert!(refusals[0].contains(field), "missing {field}: {log}");
    }
    println!("real subc-daemon 0.39: denied scope_not_carrier (final, one ERROR); targeted reserved:aft carrier accepted; runner received 1 session.send");
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[tokio::test]
#[ignore = "opt-in real-daemon runner transport; Linux only, needs test-scope-owner"]
async fn runner_notice_real_daemon_recovers_concrete_harnesses_without_model() {
    let fixture_started_at = notice_fixture_now_ms();
    let (_temp, home, _project) = hermetic_home();
    let config_path = home.join("config/cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    let mut module = config["modules"]["aft-test-scope-owner"].clone();
    module["program"] = json!(option_env!("CARGO_BIN_EXE_aft-test-scope-owner").unwrap());
    module["env"]["AFT_TEST_RUNNER_NOTICE"] = json!("1");
    module["env"]["AFT_TEST_RUNNER_ALIAS"] = json!("1");
    module["env"]["AFT_TEST_CONNECTION"] = json!(home.join("runtime/subc-connection.json"));
    for id in ["aft", "aft-test-scope-owner", "broca", "thalamus-harness"] {
        config["modules"][id] = module.clone();
    }
    std::fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let _daemon = HermeticDaemon::start(&home).await;
    let result_path = home.join("runner-outcomes.json");
    let result = wait_for_json_result(&result_path, &home, "runner alias recovery timed out").await;
    assert_eq!(result["waited_for_harness"], true);
    let received = std::fs::read_to_string(home.join("runner-received.jsonl")).unwrap();
    let records: Vec<Value> = received
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records.len(),
        3,
        "each recovered task must send once: {received}"
    );
    let log = std::fs::read_to_string(home.join("runner-transport.log")).unwrap();
    for (task, module, harness) in [
        ("bash-00000000000d0011", "broca", "broca"),
        ("bash-00000000000d0012", "thalamus-harness", "opencode2"),
        ("bash-00000000000d0013", "thalamus-harness", "pi"),
    ] {
        let matching: Vec<_> = records
            .iter()
            .filter(|record| record["session"] == task)
            .collect();
        assert_eq!(matching.len(), 1, "{task}: {received}");
        let record = matching[0];
        assert_eq!(record["module"], module);
        assert_eq!(record["harness"], harness);
        assert_eq!(record["request"]["method"], "session.send");
        assert_eq!(
            record["request"]["params"]["send_id"],
            format!("aft:bash:{task}")
        );
        let keys: std::collections::BTreeSet<_> = record["request"]["params"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from([
                "prompt",
                "send_id",
                "notice",
                "delivery",
                "dedupe_key",
                "expires_at_ms"
            ])
        );
        assert_eq!(
            record["request"]["params"]["dedupe_key"],
            format!("aft:bash-task:{task}")
        );
        assert_ordered_completion_expiry(&record["request"]["params"], fixture_started_at);
        let delivered = format!("INFO runner notice aft:bash:{task} delivered to {module} harness={harness} session={task}");
        assert_eq!(
            log.lines().filter(|line| *line == delivered).count(),
            1,
            "each accepted send logs once: {log}"
        );
    }
    println!("real daemon: adopted broca runner -> broca; thalamus runner waited for opencode2 bind; stored pi unchanged; 3 accepted sends, 3 success logs, completion dedupe keys (no model or plan)");
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[tokio::test]
#[ignore = "opt-in real-daemon consumer identity; Linux only, needs test-scope-owner"]
async fn vault_transports_real_daemon_keep_implicit_aft_principal_and_scope() {
    let (_temp, home, _project) = hermetic_home();
    let config_path = home.join("config/cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    let mut module = config["modules"]["aft-test-scope-owner"].clone();
    module["env"]["AFT_TEST_CONSUMER_IDENTITY"] = json!("1");
    module["env"]["AFT_TEST_CONNECTION"] = json!(home.join("runtime/subc-connection.json"));
    for id in ["aft", "aft-test-scope-owner", "claustrum"] {
        config["modules"][id] = module.clone();
    }
    std::fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let _daemon = HermeticDaemon::start(&home).await;
    let result_path = home.join("identity-outcomes.json");
    let result = wait_for_json_result(&result_path, &home, "vault transport timed out").await;
    let aft = json!({"kind":"reserved", "module_id":"aft"});
    for name in ["secret", "manifest"] {
        assert_eq!(result[name]["result"]["principal"], aft, "{result}");
    }
    let secret = &result["secret"]["result"];
    assert_eq!(secret["method"], "secret.use");
    assert_eq!(
        secret["identity"],
        json!({"harness":"aft-secret-use","session":"identity-proof"})
    );
    assert_eq!(
        secret["scope"]["owner"],
        json!({"kind":"reserved","module_id":"aft-test-scope-owner"})
    );
    assert_eq!(secret["scope"]["ref"], "identity-vault");
    assert_eq!(secret["scope"]["scope_epoch"], 7);
    assert_eq!(secret["scope"]["kind"], "head");
    let manifest = &result["manifest"]["result"];
    assert_eq!(manifest["method"], "manifest.latest");
    assert_eq!(
        manifest["identity"],
        json!({"harness":"aft-manifest-sync","session":"daemon"})
    );
    assert!(manifest["scope"].is_null(), "{result}");
    println!("real daemon: production secret.use and manifest.latest admitted as reserved:aft using implicit launch identity; secret scope owner/ref/epoch/kind preserved; manifest unscoped");
}

#[cfg(all(target_os = "linux", feature = "test-scope-owner"))]
#[tokio::test]
#[ignore = "opt-in real-daemon Basal capture; Linux only, needs test-scope-owner"]
async fn basal_flow_head_read_capture_uses_real_route_open() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use sha2::{Digest, Sha256};

    let (_temp, home, project) = hermetic_home();
    let script = b"export default 37;\n";
    let manifest = b"{\"id\":\"sample\"}\n";
    std::fs::create_dir(project.join("flows")).unwrap();
    std::fs::write(project.join("flows/sample.js"), script).unwrap();
    std::fs::write(project.join("flows/sample.json"), manifest).unwrap();
    let config_path = home.join("config/cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    let mut peer = config["modules"]
        .as_object_mut()
        .unwrap()
        .remove("aft-test-scope-owner")
        .unwrap();
    peer["env"]["AFT_TEST_BASAL_FLOW_READ"] = json!("1");
    config["modules"]["prefrontal"] = peer.clone();
    config["modules"]["basal"] = peer;
    config["scope_authority_owners"] = json!(["prefrontal"]);
    std::fs::write(config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let daemon = HermeticDaemon::start(&home).await;
    wait_for_scope_owner(&project).await;
    let head = SubcConsumer::connect(&daemon.connection_file, ConsumerOptions::default())
        .await
        .unwrap();
    // A cold start can still be warming AFT, and route.open then refuses with
    // module_warming instead of waiting.
    wait_for_aft_ready(&head).await;
    let capture: Value = serde_json::from_slice(include_bytes!(
        "fixtures/basal-flow-head-read-v1/request.json"
    ))
    .unwrap();
    let open_head = |scope_ref: &'static str, epoch| {
        head.open_route_scoped(
            RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            serde_json::from_value(capture["route_open"]["identity"].clone()).unwrap(),
            subc_protocol::scope::ScopeSelector::new(
                subc_protocol::Principal::Reserved {
                    module_id: "prefrontal".into(),
                },
                scope_ref,
                Some(epoch),
            ),
            options(None),
        )
    };
    let _head_route = open_head("head/fixture", 37).await.unwrap();
    // A runner closes a Fonso's route when it has the tool list, and AFT keeps
    // the policy that it stored for the scope. A read that carries the scope
    // itself still works then, and one for a flow below it doesn't.
    let closed = open_head("head/other", 38).await.unwrap();
    head.close_handle(&closed, subc_client_rs::CloseRouteOptions::default())
        .await
        .unwrap();
    std::fs::write(home.join("basal-flow-read.start"), b"ready").unwrap();

    let result = home.join("basal-flow-read.result");
    let results = wait_for_json_result(
        &result,
        &home,
        "Basal did not complete the captured requests",
    )
    .await;
    for (name, bytes) in [
        ("head-script", script.as_slice()),
        ("head-manifest", manifest.as_slice()),
        ("other-head", script.as_slice()),
        ("flow-read", script.as_slice()),
    ] {
        assert_eq!(results[name]["stage"], "file.read_exact", "{results}");
        assert_eq!(results[name]["success"], true, "{results}");
        assert_eq!(
            results[name]["body"],
            json!({
                "bytes_base64":STANDARD.encode(bytes),
                "size":bytes.len(),
                "sha256":format!("{:x}", Sha256::digest(bytes)),
            })
        );
    }
    let refused = &results["orphan"];
    assert_eq!(refused["stage"], "file.read_exact", "{results}");
    assert_eq!(refused["success"], false, "{results}");
    assert_eq!(
        refused["body"]["code"],
        "file_read_exact_route_not_admitted"
    );
    assert_eq!(refused["body"]["message"], "Route not admitted: parent: no open AFT route for the parent head scope head/other at epoch 38 (the head must have an AFT route open at the epoch core stamped).");
}
