use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use aft::config::{Config, UserServerDef};
use aft::lsp::child_registry::LspChildRegistry;
use aft::lsp::client::{LspEvent, ServerState};
use aft::lsp::manager::{LspManager, ServerAttemptResult};
use aft::lsp::registry::ServerKind;
use lsp_types::FileChangeType;
use serde_json::{json, Value};
use tempfile::tempdir;

use super::helpers::link_cached_executable;
#[cfg(unix)]
use super::helpers::warm_executable;

fn fake_server_path() -> PathBuf {
    crate::test_helpers::fake_lsp::fake_server_binary()
}

fn rust_worker_logged_manager(log: &std::path::Path) -> LspManager {
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Rust, fake_server_path());
    manager.set_extra_env(
        "AFT_FAKE_LSP_INITIALIZATION_LOG",
        &log.display().to_string(),
    );
    manager
}

/// The folder spelled the way AFT's own Cargo run sees it. On Windows a temp
/// folder can carry an 8.3 short name (`C:\Users\RUNNER~1\...` on GitHub's
/// runners), and Cargo reports paths under the working directory exactly as it
/// was set, while AFT runs Cargo from its canonical workspace root (the long
/// name, without the `\\?\` prefix). On Unix the working directory Cargo reads
/// is already resolved, so the path is used as given.
fn windows_long_path(path: &std::path::Path) -> PathBuf {
    #[cfg(windows)]
    {
        let canonical = fs::canonicalize(path).expect("canonical fixture path");
        let text = canonical.to_string_lossy().into_owned();
        match text.strip_prefix(r"\\?\") {
            Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
            _ => canonical,
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

pub(crate) fn rust_worker_policy_test_guard() -> std::sync::MutexGuard<'static, ()> {
    // These fixtures share the daemon-wide worker counter even when Rust's
    // test runner executes different modules concurrently.
    static GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn rust_worker_config_disables_all_compilation_and_head_config_is_unchanged() {
    let _guard = rust_worker_policy_test_guard();
    let (temp, file, _) = rust_fixture_files();
    let log = temp.path().join("initialization.jsonl");
    let mut manager = rust_worker_logged_manager(&log);
    let config = Config::default();
    assert_eq!(
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| startup_manager
            .ensure_server_for_file(&file, &config))
        .len(),
        1
    );
    manager.shutdown_all();
    manager.disable_rust_cargo_for_worker();
    let mut worker_config = config.clone();
    worker_config.lsp_servers.push(UserServerDef {
        id: "rust".into(),
        initialization_options: Some(json!({
            "checkOnSave": true,
            "cargo": {"buildScripts": {"enable": true}},
            "procMacro": {"enable": true},
            "cargo.buildScripts.enable": true,
            "procMacro.enable": true,
        })),
        ..Default::default()
    });
    assert_eq!(
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| startup_manager
            .ensure_server_for_file(&file, &worker_config))
        .len(),
        1
    );
    let rows: Vec<Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    let metadata = std::process::Command::new("cargo")
        .args([
            "metadata",
            "--offline",
            "--no-deps",
            "--format-version=1",
            "--locked",
        ])
        .current_dir(windows_long_path(file.parent().unwrap().parent().unwrap()))
        .output()
        .expect("fixture Cargo metadata");
    assert!(metadata.status.success(), "{metadata:?}");
    let metadata: Value = serde_json::from_slice(&metadata.stdout).unwrap();
    let analyzer_target =
        PathBuf::from(metadata["target_directory"].as_str().unwrap()).join("rust-analyzer");
    assert_eq!(
        rows[0],
        json!({
            "checkOnSave": false,
            "cargo": {
                "targetDir": true,
                "extraArgs": ["--locked"],
                "metadataExtraArgs": ["--locked"],
                "extraEnv": {"CARGO_BUILD_BUILD_DIR": analyzer_target}
            }
        }),
        "head options must differ only by the isolated Cargo build directory"
    );
    for pointer in [
        "/checkOnSave",
        "/cargo/buildScripts/enable",
        "/procMacro/enable",
    ] {
        assert_eq!(
            rows[1].pointer(pointer),
            Some(&json!(false)),
            "worker must disable {pointer}"
        );
    }
    assert_eq!(rows[1]["cargo"]["metadataExtraArgs"], json!(["--locked"]));
    assert_eq!(rows[1]["cargo.buildScripts.enable"], false);
    assert_eq!(rows[1]["procMacro.enable"], false);
}

#[test]
fn rust_worker_shared_root_restarts_head_analyzer_and_never_reenables_cargo() {
    let _guard = rust_worker_policy_test_guard();
    let (temp, file, other) = rust_fixture_files();
    let log = temp.path().join("initialization.jsonl");
    let mut manager = rust_worker_logged_manager(&log);
    let config = Config::default();
    assert_eq!(
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| startup_manager
            .ensure_server_for_file(&file, &config))
        .len(),
        1
    );
    manager.disable_rust_cargo_for_worker();
    assert_eq!(
        manager.server_count(),
        0,
        "worker admission must retire the head's analyzer"
    );
    assert_eq!(
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| startup_manager
            .ensure_server_for_file(&file, &config))
        .len(),
        1
    );
    // Simulate a primary session reading another file after a delegated
    // session arrived. Both share the root's analyzer, so the primary read
    // must not turn compilation back on for the delegated session.
    assert_eq!(
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| startup_manager
            .ensure_server_for_file(&other, &config))
        .len(),
        1
    );
    manager.disable_rust_cargo_for_worker();
    assert_eq!(manager.server_count(), 1, "worker admission is idempotent");
    let rows: Vec<Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        rows.len(),
        2,
        "the head and worker must share one replacement"
    );
    assert_eq!(rows[1]["cargo"]["buildScripts"]["enable"], false);
    assert_eq!(rows[1]["procMacro"]["enable"], false);
}

#[test]
fn rust_worker_cap_refuses_n_plus_one_without_spawn() {
    let _guard = rust_worker_policy_test_guard();
    let fixtures = (0..3).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let mut managers = fixtures
        .iter()
        .map(|(temp, _, _)| rust_worker_logged_manager(&temp.path().join("initialization.jsonl")))
        .collect::<Vec<_>>();
    for manager in &mut managers {
        manager.disable_rust_cargo_for_worker();
    }
    let config = Config::default();
    for index in 0..2 {
        assert_eq!(
            crate::test_helpers::settled_lsp(&mut managers[index], |startup_manager| {
                startup_manager.ensure_server_for_file(&fixtures[index].1, &config)
            })
            .len(),
            1
        );
    }
    let pid_dir = fixtures[2].0.path().join("pids");
    fs::create_dir(&pid_dir).unwrap();
    managers[2].set_extra_env("AFT_FAKE_LSP_PID_DIR", &pid_dir.display().to_string());
    let result = {
        let manager = std::cell::RefCell::new(&mut managers[2]);
        aft::lsp::manager::ensure_server_for_file_detailed_unlocked(
            || std::cell::RefMut::map(manager.borrow_mut(), |manager| &mut **manager),
            &fixtures[2].1,
            &config,
        )
    };
    assert!(
        result.successful.is_empty(),
        "the third analyzer must not be admitted"
    );
    let failure = result.attempts[0].result.failure_reason();
    assert!(
        failure.contains("rust_analyzer_capacity_exhausted"),
        "{failure}"
    );
    assert!(failure.contains("cap=2"), "{failure}");
    assert_eq!(
        fs::read_dir(&pid_dir).unwrap().count(),
        0,
        "capacity refusal must happen before spawning"
    );
}

#[test]
fn rust_worker_cap_admits_next_request_after_slot_release_without_restart() {
    let _guard = rust_worker_policy_test_guard();
    let fixtures = (0..3).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let mut managers = fixtures
        .iter()
        .map(|(temp, _, _)| {
            let mut manager = rust_worker_logged_manager(&temp.path().join("initialization.jsonl"));
            manager.disable_rust_cargo_for_worker();
            manager
        })
        .collect::<Vec<_>>();
    let config = Config::default();
    for index in 0..2 {
        assert_eq!(
            crate::test_helpers::settled_lsp(&mut managers[index], |startup_manager| {
                startup_manager.ensure_server_for_file(&fixtures[index].1, &config)
            })
            .len(),
            1
        );
    }
    let refused = {
        let manager = std::cell::RefCell::new(&mut managers[2]);
        aft::lsp::manager::ensure_server_for_file_detailed_unlocked(
            || std::cell::RefMut::map(manager.borrow_mut(), |manager| &mut **manager),
            &fixtures[2].1,
            &config,
        )
    };
    assert!(refused.successful.is_empty());
    assert!(refused.attempts[0]
        .result
        .failure_reason()
        .contains("rust_analyzer_capacity_exhausted"));
    let retry_while_full = {
        let manager = std::cell::RefCell::new(&mut managers[2]);
        aft::lsp::manager::ensure_server_for_file_detailed_unlocked(
            || std::cell::RefMut::map(manager.borrow_mut(), |manager| &mut **manager),
            &fixtures[2].1,
            &config,
        )
    };
    assert!(retry_while_full.successful.is_empty());
    assert!(retry_while_full.attempts[0]
        .result
        .failure_reason()
        .contains("rust_analyzer_capacity_exhausted"));
    assert_eq!(
        managers[2]
            .recent_server_exit_log_lines()
            .iter()
            .filter(|line| line.contains("rust_analyzer_capacity_exhausted"))
            .count(),
        2,
        "each request must recheck capacity rather than replay a cached failure"
    );
    drop(managers.remove(0));
    assert_eq!(
        crate::test_helpers::settled_lsp(&mut managers[1], |startup_manager| startup_manager.ensure_server_for_file(&fixtures[2].1, &config))
            .len(),
        1,
        "the very next request must start after slot release without clearing failures or restarting"
    );
}

#[test]
fn rust_worker_inspect_capacity_waits_for_released_slot() {
    use aft::lsp::manager::{start_applicable_server_unlocked, walk_applicable_area};

    let _guard = rust_worker_policy_test_guard();
    let fixtures = (0..3).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let config = Config::default();
    let mut occupied = Vec::new();
    for (temp, file, _) in &fixtures[..2] {
        let mut manager = rust_worker_logged_manager(&temp.path().join("initialization.jsonl"));
        manager.disable_rust_cargo_for_worker();
        assert_eq!(
            crate::test_helpers::settled_lsp(&mut manager, |manager| manager
                .ensure_server_for_file(file, &config))
            .len(),
            1
        );
        occupied.push(manager);
    }
    let (temp, file, _) = &fixtures[2];
    let mut manager = rust_worker_logged_manager(&temp.path().join("initialization.jsonl"));
    manager.disable_rust_cargo_for_worker();
    let walk = walk_applicable_area(temp.path(), Some(std::slice::from_ref(file)), &config, None)
        .expect("walk source");
    let snapshot = manager.classify_applicable_servers(walk, &config);
    let key = snapshot.server_keys[0].clone();
    let manager = Arc::new(parking_lot::Mutex::new(manager));
    let (send, receive) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let start_key = &key;
        let start_manager = &manager;
        let start_config = &config;
        scope.spawn(move || {
            let outcome = start_applicable_server_unlocked(
                start_manager,
                &snapshot,
                start_key,
                start_config,
                Instant::now() + Duration::from_secs(5),
            );
            send.send(outcome).unwrap();
        });
        assert!(
            matches!(
                receive.recv_timeout(Duration::from_millis(300)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "inspect must wait while both worker slots are occupied"
        );
        drop(occupied.pop());
        let outcome = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(outcome.successful.as_slice(), std::slice::from_ref(&key));
    });
}

#[test]
fn rust_worker_user_capacity_of_three_admits_three_analyzers() {
    use aft::config_resolve::{resolve_config, ConfigTier};
    use aft::lsp::manager::{
        ensure_server_for_file_detailed_unlocked, start_applicable_server_unlocked,
        walk_applicable_area,
    };

    let _guard = rust_worker_policy_test_guard();
    let resolved = resolve_config(&[ConfigTier {
        tier: "user".into(),
        source: "user.jsonc".into(),
        doc: r#"{"lsp":{"worker_rust_analyzers":3}}"#.into(),
    }]);
    assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
    let config = resolved.config;
    let fixtures = (0..4).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let mut workers = Vec::new();
    for (temp, file, _) in &fixtures[..2] {
        let mut manager = rust_worker_logged_manager(&temp.path().join("initialization.jsonl"));
        manager.disable_rust_cargo_for_worker();
        assert_eq!(
            crate::test_helpers::settled_lsp(&mut manager, |manager| manager
                .ensure_server_for_file(file, &config))
            .len(),
            1
        );
        workers.push(manager);
    }
    let (temp, file, _) = &fixtures[2];
    let mut third = rust_worker_logged_manager(&temp.path().join("initialization.jsonl"));
    third.disable_rust_cargo_for_worker();
    let walk = walk_applicable_area(temp.path(), Some(std::slice::from_ref(file)), &config, None)
        .expect("walk source");
    let snapshot = third.classify_applicable_servers(walk, &config);
    let key = &snapshot.server_keys[0];
    let third = Arc::new(parking_lot::Mutex::new(third));
    let outcome = start_applicable_server_unlocked(
        &third,
        &snapshot,
        key,
        &config,
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(outcome.successful.as_slice(), std::slice::from_ref(key));

    let (temp, file, _) = &fixtures[3];
    let mut manager = rust_worker_logged_manager(&temp.path().join("initialization.jsonl"));
    manager.disable_rust_cargo_for_worker();
    let manager = parking_lot::Mutex::new(manager);
    let result = ensure_server_for_file_detailed_unlocked(|| manager.lock(), file, &config);
    assert!(result.successful.is_empty());
    let reason = result.attempts[0].result.failure_reason();
    assert!(reason.contains("cap=3 reached (current=3)"), "{reason}");
}

#[test]
fn rust_worker_daemon_project_cap_does_not_spend_the_peer_roots_slot() {
    use aft::config_live::{reload_daemon_settings, ReloadOutcome};
    use aft::config_resolve::ConfigTier;
    use aft::context::AppContext;
    use aft::harness::Harness;
    use aft::subc_config::{with_prepared_bind_config, ApprovedUser, PreparedBindConfig};

    let _guard = rust_worker_policy_test_guard();
    crate::helpers::disable_in_process_file_watcher();
    let (peer, peer_file, _) = rust_fixture_files();
    let (project, project_file, _) = rust_fixture_files();
    let root = canonicalize_lsp_root(&project.path().join("workspace"));
    let user_tier = |limit| ConfigTier {
        tier: "user".into(),
        source: "daemon user settings".into(),
        doc: json!({"lsp":{"worker_rust_analyzers":limit}}).to_string(),
    };
    let project_tier = |format_on_edit| ConfigTier {
        tier: "user".into(),
        source: "daemon effective project settings".into(),
        doc: json!({
            "lsp":{"worker_rust_analyzers":1},
            "format_on_edit":format_on_edit,
            "indexes":{"trigram":false,"semantic":false,"callgraph":false},
        })
        .to_string(),
    };
    let user = ApprovedUser::new(user_tier(2));
    let settings = ApprovedUser::project(&user);
    settings.replace(project_tier(true));
    let prepared =
        PreparedBindConfig::read_with_approved(None, Some(&settings), &root, &Harness::Opencode)
            .unwrap();
    let assert_limits = |config: &Config, ceiling| {
        assert_eq!(config.lsp_worker_rust_analyzers, 1);
        assert_eq!(config.lsp_user_worker_rust_analyzers, Some(ceiling));
    };
    assert_limits(prepared.resolved(), 2);

    let storage = project.path().join("storage");
    let ctx = AppContext::new(
        Box::new(aft::parser::TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            storage_dir: Some(storage.clone()),
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    let request = serde_json::from_value(json!({
        "id":"configure-worker-project-limit", "command":"configure", "harness":"opencode",
        "project_root":root, "storage_dir":storage,
    }))
    .unwrap();
    let configured = with_prepared_bind_config(prepared, || {
        aft::commands::configure::handle_configure(&request, &ctx)
    });
    assert!(configured.success, "{configured:?}");
    assert_limits(&ctx.config(), 2);

    user.replace(user_tier(3));
    let _ = reload_daemon_settings(&ctx, &user);
    assert_limits(&ctx.config(), 3);
    user.replace(user_tier(2));
    let _ = reload_daemon_settings(&ctx, &user);
    settings.replace(project_tier(false));
    assert!(matches!(
        reload_daemon_settings(&ctx, &settings),
        ReloadOutcome::Reloaded { .. }
    ));
    assert_limits(&ctx.config(), 2);

    let peer_config = PreparedBindConfig::read_with_approved(
        None,
        Some(&user),
        &peer.path().join("workspace"),
        &Harness::Opencode,
    )
    .unwrap();
    let project_config = ctx.config();
    let mut peer_manager = rust_worker_logged_manager(&peer.path().join("initialization.jsonl"));
    let mut project_manager =
        rust_worker_logged_manager(&project.path().join("initialization.jsonl"));
    for (manager, file, config) in [
        (&mut peer_manager, &peer_file, peer_config.resolved()),
        (&mut project_manager, &project_file, project_config.as_ref()),
    ] {
        manager.disable_rust_cargo_for_worker();
        assert_eq!(
            crate::test_helpers::settled_lsp(manager, |manager| manager
                .ensure_server_for_file(file, config))
            .len(),
            1,
            "{file:?} should have a slot in the two-worker pool"
        );
    }
}

#[test]
fn rust_worker_cap_never_counts_or_refuses_head_analyzers() {
    let _guard = rust_worker_policy_test_guard();
    let fixtures = (0..4).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let mut managers = fixtures
        .iter()
        .map(|(temp, _, _)| rust_worker_logged_manager(&temp.path().join("initialization.jsonl")))
        .collect::<Vec<_>>();
    for index in [1, 2] {
        managers[index].disable_rust_cargo_for_worker();
    }
    // A primary-session analyzer starts before the workers; another starts
    // after both worker slots are full. Neither may consume or need a slot.
    for index in 0..4 {
        assert_eq!(
            crate::test_helpers::settled_lsp(&mut managers[index], |startup_manager| {
                startup_manager.ensure_server_for_file(&fixtures[index].1, &Config::default())
            })
            .len(),
            1,
            "head analyzers must not consume or be refused worker capacity (start {index})"
        );
    }
}

#[test]
fn lsp_child_environment_disables_optional_git_locks_unless_configured() {
    use aft::lsp::client::LspClient;

    let (temp, file, _) = rust_fixture_files();
    let root = file.parent().unwrap().parent().unwrap().to_path_buf();
    let registry = LspChildRegistry::new();
    let (events, _receiver) = crossbeam_channel::unbounded();

    let default_value_path = temp.path().join("default-git-optional-locks");
    let mut default_env = HashMap::new();
    default_env.insert(
        "AFT_FAKE_LSP_GIT_OPTIONAL_LOCKS_FILE".into(),
        default_value_path.display().to_string(),
    );
    let mut client = LspClient::spawn(
        ServerKind::Rust,
        root.clone(),
        &fake_server_path(),
        &[],
        &default_env,
        events.clone(),
        registry.clone(),
    )
    .expect("spawn fake LSP");
    client.initialize(&root, None).expect("initialize fake LSP");
    assert_eq!(
        fs::read_to_string(&default_value_path).expect("fake LSP environment marker"),
        "0",
        "AFT must disable optional Git locks for LSP children"
    );
    client.shutdown().expect("shutdown fake LSP");

    let configured_value_path = temp.path().join("configured-git-optional-locks");
    let mut configured_env = HashMap::new();
    configured_env.insert(
        "AFT_FAKE_LSP_GIT_OPTIONAL_LOCKS_FILE".into(),
        configured_value_path.display().to_string(),
    );
    configured_env.insert("GIT_OPTIONAL_LOCKS".into(), "1".into());
    let mut client = LspClient::spawn(
        ServerKind::Rust,
        root.clone(),
        &fake_server_path(),
        &[],
        &configured_env,
        events,
        registry,
    )
    .expect("spawn fake LSP with configured environment");
    client.initialize(&root, None).expect("initialize fake LSP");
    assert_eq!(
        fs::read_to_string(&configured_value_path).expect("fake LSP environment marker"),
        "1",
        "an explicit server environment value must take precedence"
    );
    client.shutdown().expect("shutdown fake LSP");
}

/// A completed spawning thread must not end the server's usable lifetime.
#[test]
fn lsp_remains_usable_after_spawning_thread_exits() {
    use aft::lsp::client::LspClient;

    let (temp, _, _) = rust_fixture_files();
    let root = temp.path().to_path_buf();
    let spawn_root = root.clone();
    let registry = LspChildRegistry::new();
    let spawn_registry = registry.clone();
    let (events, _receiver) = crossbeam_channel::unbounded();
    let mut client = thread::spawn(move || {
        LspClient::spawn(
            ServerKind::Rust,
            spawn_root,
            &fake_server_path(),
            &[],
            &HashMap::new(),
            events,
            spawn_registry,
        )
        .expect("spawn fake LSP")
    })
    .join()
    .expect("spawning thread exits");

    // Joining, rather than sleeping, puts the handshake after the spawning
    // thread has exited. Linux parent-death signals used to kill the child here.
    client
        .initialize(&root, None)
        .expect("server must answer after its spawning caller exits");
    client.shutdown().expect("server must shut down gracefully");
    drop(client);
    assert!(registry.pids().is_empty());
}

#[test]
fn inspect_deadline_does_not_kill_initializing_server() {
    use aft::lsp::manager::{start_applicable_server_unlocked, walk_applicable_area};

    let (_temp_dir, file, _) = rust_fixture_files();
    let root = file.parent().unwrap().parent().unwrap();
    let init_started = root.join("init-started");
    let init_release = root.join("init-release");
    let _release_on_drop = super::helpers::ReleaseOnDrop::new(&init_release);
    let mut config = Config::default();
    config.project_root = Some(root.to_path_buf());
    let manager = Arc::new(parking_lot::Mutex::new(LspManager::new()));
    manager
        .lock()
        .override_binary(ServerKind::Rust, fake_server_path());
    manager.lock().set_extra_env(
        "AFT_FAKE_LSP_INIT_DELAY_SIGNAL",
        init_started.to_str().unwrap(),
    );
    manager.lock().set_extra_env(
        "AFT_FAKE_LSP_INIT_RELEASE_FILE",
        init_release.to_str().unwrap(),
    );
    let walk =
        walk_applicable_area(root, Some(&[file.clone()]), &config, None).expect("walk source");
    let snapshot = manager.lock().classify_applicable_servers(walk, &config);
    assert_eq!(snapshot.server_keys.len(), 1);
    let key = snapshot.server_keys[0].clone();
    let outcome = start_applicable_server_unlocked(
        &manager,
        &snapshot,
        &key,
        &config,
        Instant::now() + Duration::from_millis(80),
    );
    assert_eq!(outcome.deadline_exceeded, Some(key.clone()));
    let until = Instant::now() + Duration::from_secs(5);
    while !init_started.exists() {
        assert!(
            Instant::now() < until,
            "fake server did not reach initialization"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(manager.lock().active_server_keys().is_empty());
    fs::write(&init_release, "release").unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until && manager.lock().active_server_keys().is_empty() {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(manager.lock().active_server_keys(), vec![key]);
    manager.lock().shutdown_all();
}

#[test]
fn inspect_initialize_timeout_releases_reservation_and_allows_retry() {
    use aft::lsp::manager::{start_applicable_server_unlocked, walk_applicable_area};

    let (temp, file, _) = rust_fixture_files();
    let root = file.parent().unwrap().parent().unwrap();
    let mut config = Config::default();
    config.project_root = Some(root.to_path_buf());
    let registry = LspChildRegistry::new();
    let manager = Arc::new(parking_lot::Mutex::new(LspManager::new()));
    manager.lock().set_child_registry(registry.clone());
    manager
        .lock()
        .override_binary(ServerKind::Rust, fake_server_path());
    let initialize_log = temp.path().join("initialize-requests");
    // The fake server never answers its first initialize, so this handshake
    // always expires. Give the server long enough to start and read the
    // request first: a slow Windows runner can take longer than a few hundred
    // milliseconds just to start the process.
    manager
        .lock()
        .set_extra_env("AFT_TEST_LSP_INITIALIZE_TIMEOUT_MS", "5000");
    manager.lock().set_extra_env(
        "AFT_FAKE_LSP_INITIALIZATION_LOG",
        &initialize_log.display().to_string(),
    );
    manager.lock().set_extra_env(
        "AFT_FAKE_LSP_INIT_NO_REPLY_ONCE",
        &temp.path().join("init-attempted").display().to_string(),
    );
    let walk =
        walk_applicable_area(root, Some(&[file.clone()]), &config, None).expect("walk source");
    let snapshot = manager.lock().classify_applicable_servers(walk, &config);
    let key = snapshot.server_keys[0].clone();
    let deadline = Instant::now() + Duration::from_millis(80);
    let outcome = start_applicable_server_unlocked(&manager, &snapshot, &key, &config, deadline);
    assert_eq!(outcome.deadline_exceeded, Some(key.clone()));
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until
        && (!registry.pids().is_empty() || !temp.path().join("init-attempted").exists())
    {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        temp.path().join("init-attempted").exists(),
        "fake server did not receive initialize"
    );
    assert!(
        registry.pids().is_empty(),
        "timed-out server was not killed"
    );

    // Keep the first handshake short to test expiry. The retry is a positive
    // wait, so use the normal 30-second handshake bound as its hang guard; load
    // in the Windows shard must not turn a valid response into a timeout.
    manager
        .lock()
        .set_extra_env("AFT_TEST_LSP_INITIALIZE_TIMEOUT_MS", "30000");
    let retry = start_applicable_server_unlocked(
        &manager,
        &snapshot,
        &key,
        &config,
        Instant::now() + Duration::from_secs(35),
    );
    assert_eq!(retry.successful, vec![key.clone()], "retry: {retry:?}");
    let initialization_requests = std::fs::read_to_string(&initialize_log)
        .expect("the fake server should log both initialization requests");
    assert_eq!(
        initialization_requests.lines().count(),
        2,
        "retry should start a fresh server instead of reusing a cached result: {initialization_requests:?}"
    );
    assert_eq!(manager.lock().active_server_keys(), vec![key]);
    manager.lock().shutdown_all();
}

fn rust_fixture_files() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let src_dir = root.join("src");
    let main_rs = src_dir.join("main.rs");
    let lib_rs = src_dir.join("lib.rs");

    fs::create_dir_all(&src_dir).unwrap();
    fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(&main_rs, "fn main() {}\n").unwrap();
    fs::write(&lib_rs, "pub fn answer() -> u32 { 42 }\n").unwrap();

    (temp_dir, main_rs, lib_rs)
}

fn rust_workspace_member_files() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let temp_dir = tempdir().unwrap();
    let workspace = temp_dir.path().join("workspace");
    let first_crate = workspace.join("crates").join("first");
    let second_crate = workspace.join("crates").join("second");
    let first_source = first_crate.join("src").join("lib.rs");
    let second_source = second_crate.join("src").join("lib.rs");

    fs::create_dir_all(first_source.parent().unwrap()).unwrap();
    fs::create_dir_all(second_source.parent().unwrap()).unwrap();
    fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/first\", \"crates/second\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for (crate_root, name) in [(&first_crate, "first"), (&second_crate, "second")] {
        fs::write(
            crate_root.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
    }
    fs::write(&first_source, "pub fn first() {}\n").unwrap();
    fs::write(&second_source, "pub fn second() {}\n").unwrap();

    (temp_dir, workspace, first_source, second_source)
}

fn canonicalize_lsp_root(path: &std::path::Path) -> PathBuf {
    let canonical = fs::canonicalize(path).expect("canonicalize test root");
    #[cfg(windows)]
    {
        let display = canonical.to_string_lossy();
        if let Some(stripped) = display.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{stripped}"));
        }
        if let Some(stripped) = display.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    canonical
}

fn collect_notification(manager: &mut LspManager, method: &str) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        for event in manager.drain_events() {
            if let LspEvent::Notification {
                method: event_method,
                params,
                ..
            } = event
            {
                if event_method == method {
                    return params.expect("notification params");
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {method}");
}

fn collect_event<F>(manager: &mut LspManager, predicate: F, timeout: Duration) -> Option<LspEvent>
where
    F: Fn(&LspEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for event in manager.drain_events() {
            if predicate(&event) {
                return Some(event);
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    None
}

fn collect_optional_notification(
    manager: &mut LspManager,
    method: &str,
    timeout: Duration,
) -> Option<Value> {
    collect_event(
        manager,
        |event| matches!(event, LspEvent::Notification { method: event_method, .. } if event_method == method),
        timeout,
    )
    .and_then(|event| match event {
        LspEvent::Notification { params, .. } => params,
        _ => None,
    })
}

fn executable_protocol_server_script() -> (tempfile::TempDir, PathBuf) {
    let temp_dir = tempdir().expect("tempdir for protocol server");
    let dir = temp_dir.path().to_path_buf();
    let script = dir.join("protocol_lsp_server.py");
    link_cached_executable(&script, PROTOCOL_SERVER.as_bytes()).expect("cache protocol server");
    #[cfg(windows)]
    {
        let wrapper = dir.join("protocol_lsp_server.cmd");
        let source = "@echo off\r\npython --version >nul 2>nul\r\nif %ERRORLEVEL% NEQ 0 goto py_launcher\r\npython \"%~dp0protocol_lsp_server.py\"\r\nexit /b %ERRORLEVEL%\r\n:py_launcher\r\npy -3 \"%~dp0protocol_lsp_server.py\"\r\n";
        link_cached_executable(&wrapper, source.as_bytes())
            .expect("cache protocol server cmd wrapper");
        (temp_dir, wrapper)
    }
    #[cfg(not(windows))]
    {
        warm_executable(&script, &["--version"]);
        (temp_dir, script)
    }
}

fn protocol_server_prerequisites_available() -> bool {
    if cfg!(windows) {
        // A Windows app execution alias can be present but exit after reporting that
        // Python is unavailable, so only a successful probe makes the fixture runnable.
        std::process::Command::new("python")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
            || std::process::Command::new("py")
                .args(["-3", "--version"])
                .output()
                .is_ok_and(|output| output.status.success())
    } else {
        true
    }
}

fn skip_if_protocol_server_prerequisites_missing() -> bool {
    if protocol_server_prerequisites_available() {
        false
    } else {
        eprintln!("skipping protocol LSP integration test: python/py launcher not available");
        true
    }
}

const PROTOCOL_SERVER: &str = r#"#!/usr/bin/env python3
import json
import os
import sys


def read_message():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line == b"\r\n":
            break
        key, value = line.decode("ascii").split(":", 1)
        headers[key.lower()] = value.strip()
    length = int(headers["content-length"])
    return json.loads(sys.stdin.buffer.read(length).decode("utf-8"))


def write_message(value):
    payload = json.dumps(value, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(b"Content-Length: " + str(len(payload)).encode("ascii") + b"\r\n\r\n" + payload)
    sys.stdout.buffer.flush()


def response(msg_id, result):
    write_message({"jsonrpc": "2.0", "id": msg_id, "result": result})


def request(msg_id, method, params):
    write_message({"jsonrpc": "2.0", "id": msg_id, "method": method, "params": params})


def notification(method, params):
    write_message({"jsonrpc": "2.0", "method": method, "params": params})


mode = os.environ.get("AFT_PROTOCOL_LSP_MODE", "watch")
next_request_id = 100
watched_count = 0

while True:
    message = read_message()
    if message is None:
        break
    method = message.get("method")
    if method == "initialize":
        capabilities = {"textDocumentSync": 1}
        if mode == "workspace-timeout":
            capabilities["diagnosticProvider"] = {
                "interFileDependencies": True,
                "workspaceDiagnostics": True,
                "identifier": "protocol-test",
            }
        if mode == "static-watch":
            capabilities["workspace"] = {
                "didChangeWatchedFiles": {"watchers": [{"globPattern": "**/*"}]}
            }
        response(message["id"], {"capabilities": capabilities})
    elif method == "initialized":
        if mode == "watch":
            request(next_request_id, "client/registerCapability", {
                "registrations": [{
                    "id": "watch-1",
                    "method": "workspace/didChangeWatchedFiles",
                    "registerOptions": {"watchers": [{"globPattern": "**/*"}]},
                }]
            })
            next_request_id += 1
    elif method == "workspace/didChangeWatchedFiles":
        watched_count += 1
        notification("custom/watchedFilesChanged", message.get("params"))
        request(next_request_id, "client/unregisterCapability", {
            "unregisterations": [{
                "id": "watch-1",
                "method": "workspace/didChangeWatchedFiles",
            }]
        })
        next_request_id += 1
    elif method == "textDocument/didSave":
        notification("custom/watchedCount", {"count": watched_count})
    elif method == "workspace/diagnostic":
        pass
    elif method == "$/cancelRequest":
        notification("custom/cancelReceived", message.get("params"))
    elif method == "shutdown":
        response(message["id"], None)
    elif method == "exit":
        break
"#;

#[test]
fn test_manager_spawns_server_on_first_touch() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Rust, fake_server_path());

    let keys = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&main_rs)
    });

    assert_eq!(keys.len(), 1);
    assert_eq!(
        keys[0].root,
        canonicalize_lsp_root(main_rs.parent().unwrap().parent().unwrap()),
        "a single-crate repository remains rooted at its own manifest"
    );
    assert_eq!(manager.active_client_count(), 1);
    let client = manager
        .client_for_file_default(&main_rs)
        .expect("missing client");
    assert_eq!(client.kind(), ServerKind::Rust);
    assert_eq!(client.state(), ServerState::Ready);
}

#[test]
fn test_manager_reuses_existing_server() {
    let (_temp_dir, main_rs, lib_rs) = rust_fixture_files();
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Rust, fake_server_path());

    let first = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&main_rs)
    });
    let second = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&lib_rs)
    });

    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(first[0], second[0]);
    assert_eq!(manager.active_client_count(), 1);
}

#[test]
fn rust_workspace_members_share_one_analyzer_root() {
    let (_temp_dir, workspace, first_source, second_source) = rust_workspace_member_files();
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Rust, fake_server_path());

    let first = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&first_source)
    });
    let second = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&second_source)
    });

    let expected_root = canonicalize_lsp_root(&workspace);
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(first[0], second[0]);
    assert_eq!(first[0].root, expected_root);
    assert_eq!(manager.active_client_count(), 1);
}

#[test]
fn test_manager_shutdown_all() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Rust, fake_server_path());

    crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&main_rs)
    });
    assert_eq!(manager.active_client_count(), 1);

    manager.shutdown_all();

    assert_eq!(manager.active_client_count(), 0);
    assert!(!manager.has_active_servers());
}

#[cfg(unix)]
#[test]
fn shutdown_taken_clients_shares_deadline_across_roots_and_reaps_every_server() {
    let fixtures = (0..6).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let registry = LspChildRegistry::new();
    let mut managers = Vec::new();
    for (_, main_rs, _) in &fixtures {
        let mut manager = LspManager::new();
        manager.set_child_registry(registry.clone());
        manager.override_binary(ServerKind::Rust, fake_server_path());
        manager.set_extra_env("AFT_FAKE_LSP_IGNORE_SHUTDOWN", "1");
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file_default(main_rs)
        });
        managers.push(manager);
    }
    let pids = registry.pids();
    assert_eq!(pids.len(), 6);
    let clients = managers
        .iter_mut()
        .flat_map(LspManager::take_all_clients)
        .collect();
    let started = Instant::now();
    let outcome = LspManager::shutdown_taken_clients(clients, registry.clone());
    let elapsed = started.elapsed();
    eprintln!(
        "drain complete to process cleanup: {} ms",
        elapsed.as_millis()
    );
    assert!(elapsed < Duration::from_secs(2), "cleanup took {elapsed:?}");
    assert_eq!(outcome.graceful, 0);
    assert_eq!(outcome.forced, 6);
    for pid in pids {
        let deadline = Instant::now() + Duration::from_secs(30);
        while aft_inspect::process::is_process_alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !aft_inspect::process::is_process_alive(pid),
            "orphaned pid {pid}"
        );
    }
    assert!(registry.pids().is_empty());
}

#[cfg(unix)]
#[test]
fn shutdown_all_bounds_unresponsive_servers_and_reaps_them() {
    let fixtures = (0..6).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let registry = LspChildRegistry::new();
    let mut manager = LspManager::new();
    manager.set_child_registry(registry.clone());
    manager.override_binary(ServerKind::Rust, fake_server_path());
    manager.set_extra_env("AFT_FAKE_LSP_IGNORE_SHUTDOWN", "1");

    for (_, main_rs, _) in &fixtures {
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file_default(main_rs)
        });
    }
    let pids = registry.pids();
    assert_eq!(pids.len(), 6, "each fixture must have its own LSP child");

    let started = Instant::now();
    let outcome = manager.shutdown_all();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "six unresponsive shutdowns must share one bounded wait"
    );
    assert_eq!(outcome.graceful, 0);
    assert_eq!(outcome.forced, 6, "shutdown summary must report forced=6");

    let deadline = Instant::now() + Duration::from_secs(5);
    for pid in pids {
        while aft_inspect::process::is_process_alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !aft_inspect::process::is_process_alive(pid),
            "timed-out LSP pid {pid} must be terminated"
        );
    }
    assert!(
        registry.pids().is_empty(),
        "reaped LSP pids must be untracked"
    );
}

/// A server that ignores both the Shutdown request and SIGTERM, and lingers
/// after its client goes away, stops only for a kill that cannot be ignored.
/// The shutdown must dispatch that kill inside its budget and leave no server
/// alive shortly afterward. The fake server's injected 30 s exit delay keeps
/// it alive even after EOF, without competing for the runner's CPUs.
#[cfg(unix)]
#[test]
fn shutdown_all_force_kills_servers_ignoring_sigterm_within_the_budget_with_delayed_exit() {
    use aft::lsp::manager::LSP_SHUTDOWN_ALL_BUDGET;

    let fixtures = (0..6).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let registry = LspChildRegistry::new();
    let mut manager = LspManager::new();
    manager.set_child_registry(registry.clone());
    manager.override_binary(ServerKind::Rust, fake_server_path());
    manager.set_extra_env("AFT_FAKE_LSP_IGNORE_SHUTDOWN", "1");
    manager.set_extra_env("AFT_FAKE_LSP_IGNORE_SIGTERM", "1");
    manager.set_extra_env("AFT_FAKE_LSP_EXIT_DELAY_MS", "30000");
    for (_, main_rs, _) in &fixtures {
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file_default(main_rs)
        });
    }
    let pids = registry.pids();
    assert_eq!(pids.len(), 6, "each fixture must have its own LSP child");

    let outcome = manager.shutdown_all();
    eprintln!("delayed-exit shutdown: {outcome:?}");
    // shutdown_deadline_does_not_wait_for_registry_cleanup in child_registry.rs
    // checks the exact 1.2 s dispatch and 1.5 s reap deadlines. The elapsed
    // time here also includes scheduling delays for the caller and real reap workers.
    let scheduling_allowance = Duration::from_millis(500);
    assert!(
        outcome.elapsed <= LSP_SHUTDOWN_ALL_BUDGET + scheduling_allowance,
        "LSP shutdown exceeded the {LSP_SHUTDOWN_ALL_BUDGET:?} budget plus \
         {scheduling_allowance:?} scheduling allowance: {outcome:?}"
    );
    assert_eq!(outcome.graceful, 0, "{outcome:?}");
    assert_eq!(outcome.forced, 6, "{outcome:?}");
    assert!(outcome.unreaped <= outcome.forced, "{outcome:?}");

    // The dispatcher and reaping workers continue after a budget timeout, so
    // every server is gone shortly after, long before its 30 s linger ends.
    let deadline = Instant::now() + Duration::from_secs(2);
    for pid in pids {
        while aft_inspect::process::is_process_alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !aft_inspect::process::is_process_alive(pid),
            "LSP pid {pid} ignored SIGTERM and survived the shutdown ({outcome:?})"
        );
    }
    while !registry.pids().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(registry.pids().is_empty(), "killed pids must be untracked");
}

#[cfg(unix)]
#[test]
fn shutdown_all_reports_graceful_servers_within_the_budget() {
    let fixtures = (0..2).map(|_| rust_fixture_files()).collect::<Vec<_>>();
    let registry = LspChildRegistry::new();
    let mut manager = LspManager::new();
    manager.set_child_registry(registry.clone());
    manager.override_binary(ServerKind::Rust, fake_server_path());

    for (_, main_rs, _) in &fixtures {
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file_default(main_rs)
        });
    }
    assert_eq!(manager.active_client_count(), 2);

    let started = Instant::now();
    let outcome = manager.shutdown_all();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "responsive LSPs must finish well within the shutdown budget"
    );
    assert_eq!(
        outcome.graceful, 2,
        "shutdown summary must report graceful=2, got {outcome:?}"
    );
    assert_eq!(outcome.forced, 0);
    assert!(
        registry.pids().is_empty(),
        "graceful LSP pids must be untracked"
    );
}

#[test]
fn test_server_lifecycle_states() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Rust, fake_server_path());

    crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&main_rs)
    });

    let client = manager
        .client_for_file_default(&main_rs)
        .expect("missing client");
    assert_eq!(client.state(), ServerState::Ready);
}

#[test]
fn test_manager_handles_missing_binary() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let mut manager = LspManager::new();
    manager.override_binary(
        ServerKind::Rust,
        PathBuf::from("/definitely/missing/fake-lsp-server"),
    );

    let keys = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&main_rs)
    });

    assert!(keys.is_empty());
    assert_eq!(manager.active_client_count(), 0);
    assert!(manager.client_for_file_default(&main_rs).is_none());
}

#[test]
fn test_custom_server_env_and_initialization_options_reach_spawned_server() {
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let main_typ = root.join("main.typ");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("typst.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(&main_typ, "= Demo\n").unwrap();

    // NOTE: id must NOT match a built-in server name. Earlier versions of this
    // test used "tinymist" — that is a built-in id, so after #56 (user entries
    // merge with matching built-ins) the registered ServerKind would be
    // ServerKind::Tinymist, not ServerKind::Custom("tinymist"). Use a clearly
    // user-only id so this test verifies the Custom code path.
    let mut env = HashMap::new();
    env.insert("AFT_TEST_LSP_ENV".to_string(), "from-config".to_string());
    let config = Config {
        lsp_servers: vec![UserServerDef {
            id: "my-typst".to_string(),
            extensions: vec!["typ".to_string()],
            binary: "tinymist".to_string(),
            args: Vec::new(),
            root_markers: vec!["typst.toml".to_string()],
            env,
            initialization_options: Some(json!({
                "exportPdf": "never",
                "nested": { "enabled": true }
            })),
            disabled: false,
        }],
        ..Config::default()
    };

    let mut manager = LspManager::new();
    manager.override_binary(
        ServerKind::Custom(Arc::from("my-typst")),
        fake_server_path(),
    );

    let keys = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file(&main_typ, &config)
    });
    assert_eq!(keys.len(), 1);
    assert_eq!(manager.active_client_count(), 1);

    let initialized = collect_notification(&mut manager, "custom/initialized");
    assert_eq!(initialized["env"]["AFT_TEST_LSP_ENV"], "from-config");
    assert_eq!(initialized["initializationOptions"]["exportPdf"], "never");
    assert_eq!(
        initialized["initializationOptions"]["nested"]["enabled"],
        true
    );
}

#[test]
fn sourcekit_scratch_path_is_per_checkout_and_outside_workspace() {
    let temp_dir = tempdir().unwrap();
    let first_root = temp_dir.path().join("first-workspace");
    let second_root = temp_dir.path().join("second-workspace");
    let first_source = swift_fixture(&first_root);
    let second_source = swift_fixture(&second_root);
    let log = temp_dir.path().join("sourcekit-initialization.jsonl");
    let cache_parent = temp_dir.path().join("cache");
    fs::create_dir(&cache_parent).unwrap();
    let mut config = Config {
        storage_dir: Some(temp_dir.path().join("storage")),
        cache_dir: Some(cache_parent),
        ..Config::default()
    };
    let warning = aft::root_cache::prepare_cache_root_for_test(&mut config);
    assert!(warning.is_none(), "cache root not enrolled: {warning:?}");
    let cache_parent = config.cache_dir.clone().unwrap();
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::SourceKit, fake_server_path());
    manager.set_extra_env(
        "AFT_FAKE_LSP_INITIALIZATION_LOG",
        &log.display().to_string(),
    );

    for source in [&first_source, &second_source] {
        let outcomes = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file_detailed(source, &config)
        });
        assert_eq!(outcomes.successful.len(), 1, "outcomes: {outcomes:?}");
    }

    let requests = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 2);
    assert!(requests
        .iter()
        .all(|request| request["workDoneProgressDebounceDuration"] == 0));
    let scratch_paths = requests
        .iter()
        .map(|request| {
            PathBuf::from(
                request["swiftPM"]["scratchPath"]
                    .as_str()
                    .expect("SourceKit scratch path must be a string"),
            )
        })
        .collect::<Vec<_>>();
    for (root, scratch) in [
        (&first_root, &scratch_paths[0]),
        (&second_root, &scratch_paths[1]),
    ] {
        assert!(
            !scratch.starts_with(root),
            "scratch path is inside the checkout: {scratch:?}"
        );
        let expected = cache_parent
            .join("aft")
            .join("inspect")
            .join(aft::path_identity::project_scope_key(root))
            .join("sourcekit-lsp");
        assert_eq!(scratch.parent(), Some(expected.as_path()));
        assert!(scratch
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("toolchain-")));
    }
    assert_ne!(scratch_paths[0], scratch_paths[1]);
}

#[test]
fn sourcekit_refuses_a_replaced_cache_root_before_spawn() {
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let source = swift_fixture(&root);
    let log = temp_dir.path().join("sourcekit-initialization.jsonl");
    let cache_parent = temp_dir.path().join("cache-volume");
    fs::create_dir(&cache_parent).unwrap();
    let mut config = Config {
        storage_dir: Some(temp_dir.path().join("storage")),
        cache_dir: Some(cache_parent.clone()),
        ..Config::default()
    };
    let warning = aft::root_cache::prepare_cache_root_for_test(&mut config);
    assert!(warning.is_none(), "cache root not enrolled: {warning:?}");
    // Release the lease before replacing the volume so this also runs on Windows.
    config.cache_lease = None;
    fs::remove_dir_all(&cache_parent).unwrap();
    fs::create_dir(&cache_parent).unwrap();

    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::SourceKit, fake_server_path());
    manager.set_extra_env(
        "AFT_FAKE_LSP_INITIALIZATION_LOG",
        &log.display().to_string(),
    );
    let outcomes = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&source, &config)
    });

    assert!(outcomes.successful.is_empty(), "outcomes: {outcomes:?}");
    let Some(ServerAttemptResult::SpawnFailed { reason, .. }) =
        outcomes.attempts.first().map(|attempt| &attempt.result)
    else {
        panic!("SourceKit was not refused before spawning: {outcomes:?}");
    };
    assert!(
        reason.contains(aft::root_cache::CACHE_DIR_UNAVAILABLE),
        "unexpected refusal: {reason}"
    );
    assert!(!log.exists(), "SourceKit received an initialize request");
    assert_eq!(
        fs::read_dir(&cache_parent).unwrap().count(),
        0,
        "the replacement cache volume was populated"
    );
}

#[test]
fn sourcekit_user_initialization_options_win() {
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let source = swift_fixture(&root);
    let override_scratch = temp_dir.path().join("user-sourcekit-scratch");
    let log = temp_dir.path().join("sourcekit-initialization.jsonl");
    let config = Config {
        storage_dir: Some(temp_dir.path().join("storage")),
        cache_dir: Some(temp_dir.path().join("cache")),
        lsp_servers: vec![UserServerDef {
            id: "sourcekit-lsp".to_string(),
            extensions: Vec::new(),
            binary: String::new(),
            args: Vec::new(),
            root_markers: Vec::new(),
            env: HashMap::new(),
            initialization_options: Some(json!({
                "swiftPM": {
                    "scratchPath": override_scratch.to_string_lossy(),
                    "userSwiftPMSetting": true
                },
                "userTopLevelSetting": "kept",
                "workDoneProgressDebounceDuration": 2
            })),
            disabled: false,
        }],
        ..Config::default()
    };
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::SourceKit, fake_server_path());
    manager.set_extra_env(
        "AFT_FAKE_LSP_INITIALIZATION_LOG",
        &log.display().to_string(),
    );

    let outcomes = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&source, &config)
    });
    assert_eq!(outcomes.successful.len(), 1, "outcomes: {outcomes:?}");
    let request =
        serde_json::from_str::<Value>(fs::read_to_string(&log).unwrap().trim_end()).unwrap();
    assert_eq!(
        request["swiftPM"]["scratchPath"],
        override_scratch.to_string_lossy().as_ref()
    );
    assert_eq!(request["swiftPM"]["userSwiftPMSetting"], true);
    assert_eq!(request["userTopLevelSetting"], "kept");
    assert_eq!(request["workDoneProgressDebounceDuration"], 2);
}

fn swift_fixture(root: &std::path::Path) -> PathBuf {
    let source = root.join("Sources/Example/Example.swift");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(root.join("Package.swift"), "// swift-tools-version: 5.9\n").unwrap();
    fs::write(&source, "struct Example {}\n").unwrap();
    source
}

#[test]
fn astro_uses_the_nearest_project_typescript_sdk() {
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let member = root.join("apps/site");
    let page = member.join("src/page.astro");
    let root_tsdk = root.join("node_modules/typescript/lib");
    let member_tsdk = member.join("node_modules/typescript/lib");
    fs::create_dir_all(page.parent().unwrap()).unwrap();
    fs::create_dir_all(&root_tsdk).unwrap();
    fs::create_dir_all(&member_tsdk).unwrap();
    fs::write(root.join("bun.lock"), "").unwrap();
    fs::write(&page, "---\n---\n<h1>Astro</h1>\n").unwrap();
    fs::write(root_tsdk.join("typescript.js"), "").unwrap();
    fs::write(member_tsdk.join("tsserverlibrary.js"), "").unwrap();
    let config = Config {
        project_root: Some(root),
        ..Config::default()
    };
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Astro, fake_server_path());

    let outcomes = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&page, &config)
    });
    assert_eq!(outcomes.successful.len(), 1, "outcomes: {outcomes:?}");
    let initialized = collect_notification(&mut manager, "custom/initialized");
    // Compare with normalized separators: the product joins the tsdk tail with
    // native separators on Windows, while this fixture's PathBuf keeps the
    // forward slashes it was built with - a byte comparison of the two
    // spellings of one path fails on Windows only.
    let sent_tsdk = initialized["initializationOptions"]["typescript"]["tsdk"]
        .as_str()
        .expect("tsdk is a string")
        .replace('\\', "/");
    assert_eq!(sent_tsdk, member_tsdk.to_string_lossy().replace('\\', "/"));
}

#[test]
fn astro_user_initialization_options_override_the_computed_tsdk() {
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let page = root.join("src/page.astro");
    let computed_tsdk = root.join("node_modules/typescript/lib");
    fs::create_dir_all(page.parent().unwrap()).unwrap();
    fs::create_dir_all(&computed_tsdk).unwrap();
    fs::write(root.join("bun.lock"), "").unwrap();
    fs::write(&page, "<h1>Astro</h1>\n").unwrap();
    fs::write(computed_tsdk.join("typescript.js"), "").unwrap();
    let config = Config {
        project_root: Some(root),
        lsp_servers: vec![UserServerDef {
            id: "astro".to_string(),
            extensions: Vec::new(),
            binary: String::new(),
            args: Vec::new(),
            root_markers: Vec::new(),
            env: HashMap::new(),
            initialization_options: Some(json!({
                "typescript": { "tsdk": "/configured/typescript/lib" },
                "astro": { "feature": true }
            })),
            disabled: false,
        }],
        ..Config::default()
    };
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Astro, fake_server_path());

    let outcomes = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&page, &config)
    });
    assert_eq!(outcomes.successful.len(), 1, "outcomes: {outcomes:?}");
    let initialized = collect_notification(&mut manager, "custom/initialized");
    assert_eq!(
        initialized["initializationOptions"]["typescript"]["tsdk"],
        "/configured/typescript/lib"
    );
    assert_eq!(
        initialized["initializationOptions"]["astro"]["feature"],
        true
    );
}

#[test]
fn astro_without_project_typescript_is_unavailable_without_spawning() {
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let page = root.join("src/page.astro");
    let started_signal = temp_dir.path().join("astro-started");
    fs::create_dir_all(page.parent().unwrap()).unwrap();
    fs::write(root.join("bun.lock"), "").unwrap();
    fs::write(&page, "<h1>Astro</h1>\n").unwrap();
    let config = Config {
        project_root: Some(root),
        ..Config::default()
    };
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Astro, fake_server_path());
    manager.set_extra_env(
        "AFT_FAKE_LSP_STARTED_SIGNAL",
        &started_signal.to_string_lossy(),
    );

    let outcomes = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&page, &config)
    });
    assert!(outcomes.successful.is_empty());
    let astro_attempt = outcomes
        .attempts
        .iter()
        .find(|attempt| attempt.server_id == "astro")
        .expect("Astro attempt");
    match &astro_attempt.result {
        ServerAttemptResult::SpawnFailed { reason, .. } => assert!(
            reason.contains("astro-ls requires a project TypeScript install; none found"),
            "unexpected reason: {reason}"
        ),
        result => panic!("unexpected Astro result: {result:?}"),
    }
    assert_eq!(manager.active_client_count(), 0);
    assert!(
        !started_signal.exists(),
        "astro-ls process started without a project TypeScript SDK"
    );
}

#[test]
fn watched_file_capability_defaults_false_when_initialize_has_no_field() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let config = Config::default();
    let mut manager = LspManager::new();
    manager.override_binary(ServerKind::Rust, fake_server_path());
    // Drive the fake server to OMIT workspace.didChangeWatchedFiles from its
    // initialize result so the client's capability tracker defaults to false.
    manager.set_extra_env("AFT_FAKE_LSP_NO_WATCHED_FILES", "1");

    let keys = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file(&main_rs, &config)
    });
    assert_eq!(keys.len(), 1);

    let client = manager.client_for_file(&main_rs, &config).expect("client");
    assert!(
        !client.supports_watched_files(),
        "missing explicit didChangeWatchedFiles capability should default to false"
    );
}

#[test]
fn watched_file_batch_continues_after_a_server_rejects_send() {
    assert!(
        protocol_server_prerequisites_available(),
        "protocol fixture requires Python"
    );
    let temp = tempdir().unwrap();
    let physical_roots = temp.path().join("physical-roots");
    fs::create_dir_all(&physical_roots).unwrap();
    // Exercise caller aliases on Linux as well as macOS's /var spelling.
    #[cfg(unix)]
    let caller_roots = {
        let alias = temp.path().join("caller-roots");
        std::os::unix::fs::symlink(&physical_roots, &alias).unwrap();
        alias
    };
    #[cfg(not(unix))]
    let caller_roots = physical_roots;
    let (_script_dir, script) = executable_protocol_server_script();
    let mut manager = LspManager::new();
    let mut config = Config::default();
    let mut sources = Vec::new();
    for id in ["batch-a", "batch-b"] {
        let root = caller_roots.join(id);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("marker.txt"), "marker").unwrap();
        let source = root.join(format!("main.{id}"));
        fs::write(&source, "content").unwrap();
        config.lsp_servers.push(UserServerDef {
            id: id.into(),
            extensions: vec![id.into()],
            binary: id.into(),
            args: Vec::new(),
            root_markers: vec!["marker.txt".into()],
            env: HashMap::new(),
            initialization_options: None,
            disabled: false,
        });
        manager.override_binary(ServerKind::Custom(Arc::from(id)), script.clone());
        sources.push(source);
    }
    let mut sources_by_key = HashMap::new();
    for source in sources {
        let started = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file(&source, &config)
        });
        assert_eq!(started.len(), 1, "the fixture must start one producer");
        let key = started
            .into_iter()
            .next()
            .expect("one producer was started");
        #[cfg(unix)]
        assert_ne!(
            key.root.as_path(),
            source.parent().unwrap(),
            "the caller alias must differ from the product's canonical identity"
        );
        sources_by_key.insert(key, source);
        collect_event(
            &mut manager,
            |event| {
                matches!(event,
            LspEvent::ServerRequest { method, .. } if method == "client/registerCapability")
            },
            Duration::from_secs(5),
        )
        .expect("watch registration");
    }
    // Use the manager's own iteration order so the rejected send precedes the
    // healthy recipient without depending on HashMap's randomized ordering.
    let keys = manager.active_server_keys();
    let [failed_key, healthy_key] = keys.as_slice() else {
        panic!("expected two fixture producers, got {keys:?}");
    };
    let failed_source = sources_by_key
        .get(failed_key)
        .unwrap_or_else(|| panic!("failed producer key {failed_key:?} has no fixture source"));
    assert!(
        sources_by_key.contains_key(healthy_key),
        "healthy producer key {healthy_key:?} has no fixture source"
    );
    let failed = manager.client_for_file_mut(failed_source, &config).unwrap();
    failed.shutdown().unwrap();
    assert!(
        failed.child_exited(),
        "shutdown must reap the fixture child"
    );
    let changes = keys
        .iter()
        .map(|key| (key.root.join("config.json"), FileChangeType::CHANGED))
        .collect::<Vec<_>>();
    assert!(manager
        .notify_files_watched_changed(&changes, &config)
        .is_err());
    let received = collect_notification(&mut manager, "custom/watchedFilesChanged");
    assert_eq!(received["changes"].as_array().unwrap().len(), 1);
    assert_eq!(
        received["changes"][0]["uri"],
        aft::lsp::position::uri_for_path(&healthy_key.root.join("config.json"))
            .unwrap()
            .as_str()
    );
}

#[test]
fn echoed_client_watched_file_capability_does_not_enable_notifications() {
    if skip_if_protocol_server_prerequisites_missing() {
        return;
    }
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let source = root.join("main.staticwatch");
    let changed = root.join("config.json");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("marker.txt"), "marker\n").unwrap();
    fs::write(&source, "content\n").unwrap();
    fs::write(&changed, "{}\n").unwrap();

    let config = Config {
        lsp_servers: vec![UserServerDef {
            id: "protocol-static-watch".to_string(),
            extensions: vec!["staticwatch".to_string()],
            binary: "protocol-static-watch".to_string(),
            args: Vec::new(),
            root_markers: vec!["marker.txt".to_string()],
            env: HashMap::new(),
            initialization_options: None,
            disabled: false,
        }],
        ..Config::default()
    };
    let server_kind = ServerKind::Custom(Arc::from("protocol-static-watch"));
    // Declared before the manager so the script outlives the server it runs.
    let (_protocol_server_dir, protocol_server) = executable_protocol_server_script();
    let mut manager = LspManager::new();
    manager.override_binary(server_kind, protocol_server);
    manager.set_extra_env("AFT_PROTOCOL_LSP_MODE", "static-watch");

    let keys = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file(&source, &config)
    });
    assert_eq!(keys.len(), 1);
    assert!(
        !manager
            .client_for_file(&source, &config)
            .expect("client")
            .supports_watched_files(),
        "a client capability echoed by the server must not enable notifications"
    );

    manager
        .notify_files_watched_changed(&[(changed, FileChangeType::CHANGED)], &config)
        .expect("send watched-file change");

    manager
        .client_for_file_mut(&source, &config)
        .unwrap()
        .send_notification::<lsp_types::notification::DidSaveTextDocument>(
            lsp_types::DidSaveTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier::new(
                    aft::lsp::position::uri_for_path(&source).unwrap(),
                ),
                text: None,
            },
        )
        .unwrap();
    let barrier = collect_notification(&mut manager, "custom/watchedCount");
    assert_eq!(
        barrier["count"], 0,
        "unregistered server received watched-file notifications"
    );
}

#[test]
fn watched_file_notifications_require_dynamic_registration_and_stop_after_unregister() {
    if skip_if_protocol_server_prerequisites_missing() {
        return;
    }
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let source = root.join("main.watchtest");
    let changed = root.join("config.json");
    let created = root.join("created.json");
    let deleted = root.join("deleted.json");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("marker.txt"), "marker\n").unwrap();
    fs::write(&source, "content\n").unwrap();
    fs::write(&changed, "{}\n").unwrap();

    let config = Config {
        lsp_servers: vec![UserServerDef {
            id: "protocol-watch".to_string(),
            extensions: vec!["watchtest".to_string()],
            binary: "protocol-watch".to_string(),
            args: Vec::new(),
            root_markers: vec!["marker.txt".to_string()],
            env: HashMap::new(),
            initialization_options: None,
            disabled: false,
        }],
        ..Config::default()
    };
    let server_kind = ServerKind::Custom(Arc::from("protocol-watch"));
    // Declared before the manager so the script outlives the server it runs.
    let (_protocol_server_dir, protocol_server) = executable_protocol_server_script();
    let mut manager = LspManager::new();
    manager.override_binary(server_kind, protocol_server);
    manager.set_extra_env("AFT_PROTOCOL_LSP_MODE", "watch");

    let keys = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file(&source, &config)
    });
    assert_eq!(keys.len(), 1);

    let registered = collect_event(
        &mut manager,
        |event| {
            matches!(
                event,
                LspEvent::ServerRequest { method, .. }
                    if method == "client/registerCapability"
            )
        },
        Duration::from_secs(2),
    );
    assert!(
        registered.is_some(),
        "server did not register watched files"
    );

    manager
        .notify_files_watched_changed(
            &[
                (changed.clone(), FileChangeType::CHANGED),
                (created, FileChangeType::CREATED),
                (deleted, FileChangeType::DELETED),
            ],
            &config,
        )
        .expect("send watched-file change");
    let watched = collect_optional_notification(
        &mut manager,
        "custom/watchedFilesChanged",
        Duration::from_secs(2),
    )
    .expect("registered server should receive watched-file notification");
    let event_types: Vec<i64> = watched["changes"]
        .as_array()
        .expect("changes array")
        .iter()
        .map(|change| change["type"].as_i64().expect("type number"))
        .collect();
    assert_eq!(event_types, vec![2, 1, 3]);

    thread::sleep(Duration::from_millis(100));
    let _ = manager.drain_events();

    manager
        .notify_files_watched_changed(&[(changed, FileChangeType::CHANGED)], &config)
        .expect("skip after unregister");
    assert!(
        collect_optional_notification(
            &mut manager,
            "custom/watchedFilesChanged",
            Duration::from_millis(250),
        )
        .is_none(),
        "unregistered server must not receive watched-file notification"
    );
}

#[test]
fn workspace_pull_timeout_sends_cancel_request() {
    if skip_if_protocol_server_prerequisites_missing() {
        return;
    }
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path().join("workspace");
    let source = root.join("main.wspull");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("marker.txt"), "marker\n").unwrap();
    fs::write(&source, "content\n").unwrap();

    let config = Config {
        lsp_servers: vec![UserServerDef {
            id: "protocol-workspace".to_string(),
            extensions: vec!["wspull".to_string()],
            binary: "protocol-workspace".to_string(),
            args: Vec::new(),
            root_markers: vec!["marker.txt".to_string()],
            env: HashMap::new(),
            initialization_options: None,
            disabled: false,
        }],
        ..Config::default()
    };
    let server_kind = ServerKind::Custom(Arc::from("protocol-workspace"));
    // Declared before the manager so the script outlives the server it runs.
    let (_protocol_server_dir, protocol_server) = executable_protocol_server_script();
    let mut manager = LspManager::new();
    manager.override_binary(server_kind, protocol_server);
    manager.set_extra_env("AFT_PROTOCOL_LSP_MODE", "workspace-timeout");

    let keys = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file(&source, &config)
    });
    assert_eq!(keys.len(), 1);

    let started = Instant::now();
    let result = manager
        .pull_workspace_diagnostics(&keys[0], Some(Duration::from_millis(200)))
        .expect("workspace pull result");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(result.cancelled);
    assert!(!result.complete);

    let cancel = collect_optional_notification(
        &mut manager,
        "custom/cancelReceived",
        Duration::from_secs(2),
    )
    .expect("server should receive $/cancelRequest");
    assert!(
        cancel.get("id").is_some(),
        "cancel params should include request id"
    );
}

// ---------------------------------------------------------------------------
// Failed-spawn dedup tests
//
// Regression: before v0.19.1, every file open / didChange / lsp_diagnostics
// call retried `spawn_server` for a (kind, root) pair that had already failed
// once. typescript-language-server failing on "Could not find a valid
// TypeScript installation" produced a fresh ERROR log per request.
//
// The fix caches the classified spawn-failure result per `(kind, root)` and
// skips re-spawn attempts. These tests pin that contract.
// ---------------------------------------------------------------------------

#[test]
fn failed_spawn_is_cached_and_not_retried_on_second_call() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let mut manager = LspManager::new();
    // Override with a binary that doesn't exist → spawn classifies as
    // BinaryNotInstalled.
    manager.override_binary(
        ServerKind::Rust,
        PathBuf::from("/definitely/missing/fake-lsp-server-XYZZY"),
    );

    // First call — must produce a BinaryNotInstalled attempt.
    let first = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs, &Config::default())
    });
    assert_eq!(first.attempts.len(), 1);
    let first_result = &first.attempts[0].result;
    assert!(
        matches!(first_result, ServerAttemptResult::BinaryNotInstalled { .. })
            || matches!(first_result, ServerAttemptResult::SpawnFailed { .. }),
        "first call should classify as BinaryNotInstalled or SpawnFailed, got {first_result:?}"
    );
    assert_eq!(manager.active_client_count(), 0);

    // Second call — must return the SAME cached classification, no new spawn.
    let second = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs, &Config::default())
    });
    assert_eq!(second.attempts.len(), 1);
    let second_result = &second.attempts[0].result;
    // The cached result is cloned, so the variant must match the first call's.
    assert_eq!(
        std::mem::discriminant(first_result),
        std::mem::discriminant(second_result),
        "cached failure must replay with the same variant"
    );
    assert_eq!(manager.active_client_count(), 0);
}

#[test]
fn failed_spawn_dedup_persists_across_many_calls() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let mut manager = LspManager::new();
    manager.override_binary(
        ServerKind::Rust,
        PathBuf::from("/definitely/missing/fake-lsp-server-XYZZY"),
    );

    // Simulate the production case: many file events in a row. Without dedup,
    // each one would log a fresh ERROR and try to spawn the missing binary.
    for _ in 0..10 {
        let outcome = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file_detailed(&main_rs, &Config::default())
        });
        assert_eq!(outcome.attempts.len(), 1);
        assert_eq!(manager.active_client_count(), 0);
    }
}

#[test]
fn failed_spawn_for_one_root_does_not_block_a_different_root() {
    // The cache key is (ServerKind, workspace_root). A failed spawn for
    // workspace A must NOT prevent spawn attempts for an unrelated workspace
    // B — they're independent server instances.
    let (_temp_dir_a, main_rs_a, _lib_rs_a) = rust_fixture_files();
    let (_temp_dir_b, main_rs_b, _lib_rs_b) = rust_fixture_files();
    let mut manager = LspManager::new();

    // First override: missing binary → workspace A fails.
    manager.override_binary(
        ServerKind::Rust,
        PathBuf::from("/definitely/missing/fake-lsp-server-XYZZY"),
    );
    let outcome_a = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs_a, &Config::default())
    });
    assert_eq!(outcome_a.successful.len(), 0);
    assert_eq!(manager.active_client_count(), 0);

    // Now point to a working binary. Workspace A is still cached as failed
    // (we don't auto-recover at runtime — the user has to fix env + restart),
    // but workspace B should spawn cleanly.
    manager.override_binary(ServerKind::Rust, fake_server_path());

    // Workspace A still returns the cached failure (no retry on a different
    // binary path — the cache deliberately survives override changes mid-session
    // because runtime overrides are a test-only feature).
    let outcome_a_again = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs_a, &Config::default())
    });
    assert_eq!(outcome_a_again.successful.len(), 0);

    // Workspace B is a fresh (kind, root) pair → not in the failed cache → spawns.
    let outcome_b = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs_b, &Config::default())
    });
    assert_eq!(outcome_b.successful.len(), 1);
    assert_eq!(manager.active_client_count(), 1);
}

// ---------------------------------------------------------------------------
// Transient start failures (cortexkit/aft#392)
//
// A server that missed the `initialize` handshake budget once (Eclipse JDTLS
// on a cold, large Maven repository) used to be cached as failed until the
// daemon restarted. Transient failures are now retried after a backoff
// window; permanent ones (missing binary, recognised configuration errors)
// still replay until the search paths or the configuration change.
// ---------------------------------------------------------------------------

/// A retry clock frozen at its creation time that moves only when the test
/// adds milliseconds to the returned offset.
fn movable_retry_clock() -> (aft::lsp::manager::RetryClock, Arc<AtomicU64>) {
    let origin = Instant::now();
    let offset = Arc::new(AtomicU64::new(0));
    let reader = Arc::clone(&offset);
    let clock = aft::lsp::manager::RetryClock::from_fn(move || {
        origin + Duration::from_millis(reader.load(Ordering::SeqCst))
    });
    (clock, offset)
}

/// How many fake server processes have started, from the files the fake
/// server writes into `AFT_FAKE_LSP_PID_DIR`.
fn fake_server_spawns(pid_dir: &std::path::Path) -> usize {
    fs::read_dir(pid_dir)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

#[test]
fn transient_handshake_timeout_is_retried_after_backoff_window() {
    use aft::lsp::manager::{start_applicable_server_unlocked, walk_applicable_area};

    let (temp, file, _) = rust_fixture_files();
    let root = file.parent().unwrap().parent().unwrap();
    let config = Config {
        project_root: Some(root.to_path_buf()),
        ..Config::default()
    };
    let pid_dir = temp.path().join("spawns");
    fs::create_dir_all(&pid_dir).unwrap();
    let (clock, offset) = movable_retry_clock();
    let manager = Arc::new(parking_lot::Mutex::new(LspManager::new()));
    {
        let mut manager = manager.lock();
        manager.override_binary(ServerKind::Rust, fake_server_path());
        manager.set_retry_clock(clock);
        // Force the first attempt to time out without relying on the child
        // writing a one-shot marker before the handshake budget expires.
        manager.set_extra_env("AFT_TEST_LSP_INITIALIZE_TIMEOUT_MS", "300");
        manager.set_extra_env("AFT_FAKE_LSP_INIT_NO_REPLY", "1");
    }
    // Wait for the startup outcome. The caller's watchdog outlasts even
    // the normal 30-second initialize budget.
    let start = || {
        let walk = walk_applicable_area(root, Some(std::slice::from_ref(&file)), &config, None)
            .expect("walk source");
        let snapshot = manager.lock().classify_applicable_servers(walk, &config);
        assert_eq!(snapshot.server_keys.len(), 1);
        let key = snapshot.server_keys[0].clone();
        let outcome = start_applicable_server_unlocked(
            &manager,
            &snapshot,
            &key,
            &config,
            Instant::now() + Duration::from_secs(35),
        );
        (key, outcome)
    };

    let (key, first) = start();
    assert!(first.successful.is_empty(), "first start: {first:?}");
    assert_eq!(first.failures.len(), 1, "first start: {first:?}");
    assert_eq!(first.deadline_exceeded, None, "first start: {first:?}");
    let first_reason = first.failures[0].reason();
    assert!(
        first_reason.starts_with("transient failure, will retry after 2s: "),
        "first reason: {first_reason}"
    );
    assert!(
        first_reason.contains("timed out waiting for 'initialize' response"),
        "first reason: {first_reason}"
    );

    {
        let mut manager = manager.lock();
        // Let subsequent children answer initialize under the normal handshake
        // budget. The short timeout was only for provoking the first failure.
        manager.set_extra_env("AFT_FAKE_LSP_INIT_NO_REPLY", "0");
        manager.set_extra_env("AFT_TEST_LSP_INITIALIZE_TIMEOUT_MS", "0");
        // Only count later spawns: the first child may be killed before it
        // gets a chance to write its PID file.
        manager.set_extra_env("AFT_FAKE_LSP_PID_DIR", &pid_dir.display().to_string());
    }

    // Inside the backoff window the cached failure is replayed: no spawn.
    offset.fetch_add(1_000, Ordering::SeqCst);
    let (_, inside_window) = start();
    assert!(inside_window.successful.is_empty(), "{inside_window:?}");
    assert_eq!(inside_window.failures.len(), 1, "{inside_window:?}");
    assert_eq!(
        fake_server_spawns(&pid_dir),
        0,
        "a request inside the backoff window must not spawn the server"
    );
    let replayed_reason = inside_window.failures[0].reason();
    assert!(
        replayed_reason.starts_with("transient failure, will retry after 1s: "),
        "replayed reason: {replayed_reason}"
    );

    // Once the window has passed, the next request starts the server again,
    // and this time the handshake succeeds.
    offset.fetch_add(1_001, Ordering::SeqCst);
    let (_, after_window) = start();
    assert_eq!(
        fake_server_spawns(&pid_dir),
        1,
        "expected a fresh spawn once the backoff window passed: {after_window:?}"
    );
    assert_eq!(
        after_window.successful,
        vec![key.clone()],
        "{after_window:?}"
    );
    assert_eq!(manager.lock().active_server_keys(), vec![key]);

    manager.lock().shutdown_all();
}

/// The file-event path (`lsp_diagnostics`, edits) retries a transient
/// failure the same way the inspect path does.
#[test]
fn transient_handshake_timeout_on_file_events_is_retried_after_backoff_window() {
    let (temp, main_rs, lib_rs) = rust_fixture_files();
    let pid_dir = temp.path().join("spawns");
    fs::create_dir_all(&pid_dir).unwrap();
    let (clock, offset) = movable_retry_clock();
    let mut manager = LspManager::new();
    let registry = LspChildRegistry::new();
    manager.set_child_registry(registry.clone());
    manager.override_binary(ServerKind::Rust, fake_server_path());
    manager.set_retry_clock(clock);
    manager.set_extra_env("AFT_TEST_LSP_INITIALIZE_TIMEOUT_MS", "300");
    // Every child started with this setting ignores `initialize`, so the first
    // attempt always times out. A one-shot "stall only the first initialize"
    // marker is not enough: on a loaded runner the first child can be killed
    // at the 300 ms budget before it reads `initialize` and writes the marker,
    // and then the retry is the child that stalls.
    manager.set_extra_env("AFT_FAKE_LSP_INIT_NO_REPLY", "1");

    let first = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs, &Config::default())
    });
    assert!(first.successful.is_empty(), "{first:?}");
    let ServerAttemptResult::SpawnFailed { reason, .. } = &first.attempts[0].result else {
        panic!("expected a spawn failure: {first:?}");
    };
    assert!(
        reason.starts_with("transient failure, will retry after 2s: "),
        "{reason}"
    );
    assert!(
        reason.contains("timed out waiting for 'initialize' response"),
        "{reason}"
    );
    let tracked_pids = registry.pids();
    assert!(
        tracked_pids.is_empty(),
        "timeout left PIDs tracked: {tracked_pids:?}"
    );
    // The parent-side reader knows the PID even if the child timed out before
    // it could write a marker file.
    let until = Instant::now() + Duration::from_secs(10);
    let pid = loop {
        if let Some(pid) = manager
            .drain_events()
            .events
            .into_iter()
            .find_map(|event| match event {
                LspEvent::ServerExited { pid, .. } => Some(pid),
                _ => None,
            })
        {
            break pid;
        }
        assert!(
            Instant::now() < until,
            "no exit event for the timed-out server"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(
        !aft::bash_background::process::is_process_alive(pid),
        "timeout left the first server alive at pid {pid}"
    );
    // The short timeout and the silent server only provoke the first failure.
    // Later children answer `initialize` under the normal handshake budget, so
    // a slow runner can't fail the retry a second time.
    manager.set_extra_env("AFT_FAKE_LSP_INIT_NO_REPLY", "0");
    manager.set_extra_env("AFT_TEST_LSP_INITIALIZE_TIMEOUT_MS", "0");
    // Only count later spawns: the first child may be killed before it gets
    // a chance to write its PID file.
    manager.set_extra_env("AFT_FAKE_LSP_PID_DIR", &pid_dir.display().to_string());

    // Every file event inside the window replays the failure.
    for _ in 0..5 {
        offset.fetch_add(300, Ordering::SeqCst);
        let replay = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file_detailed(&lib_rs, &Config::default())
        });
        assert!(replay.successful.is_empty(), "{replay:?}");
    }
    assert_eq!(
        fake_server_spawns(&pid_dir),
        0,
        "no spawn inside the window"
    );

    offset.fetch_add(500, Ordering::SeqCst);
    let retried = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs, &Config::default())
    });
    assert_eq!(fake_server_spawns(&pid_dir), 1, "{retried:?}");
    assert_eq!(retried.successful.len(), 1, "{retried:?}");
    assert_eq!(manager.active_client_count(), 1);
    manager.shutdown_all();
}

/// A missing binary is a permanent failure: it is replayed, without a spawn,
/// long after any transient backoff window would have passed, even once the
/// binary exists. Only a search-path or configuration change clears it.
#[test]
fn permanent_missing_binary_failure_is_replayed_after_backoff_window() {
    let (temp, main_rs, _lib_rs) = rust_fixture_files();
    let pid_dir = temp.path().join("spawns");
    fs::create_dir_all(&pid_dir).unwrap();
    let (clock, offset) = movable_retry_clock();
    let mut manager = LspManager::new();
    manager.set_retry_clock(clock);
    manager.set_extra_env("AFT_FAKE_LSP_PID_DIR", &pid_dir.display().to_string());
    manager.override_binary(
        ServerKind::Rust,
        PathBuf::from("/definitely/missing/fake-lsp-server-XYZZY"),
    );
    let first = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs, &Config::default())
    });
    assert!(
        matches!(
            first.attempts[0].result,
            ServerAttemptResult::BinaryNotInstalled { .. }
        ),
        "{first:?}"
    );

    // Make the binary available, then step past the longest backoff.
    manager.override_binary(ServerKind::Rust, fake_server_path());
    offset.fetch_add(60 * 60 * 1_000, Ordering::SeqCst);
    let later = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_detailed(&main_rs, &Config::default())
    });
    assert!(
        matches!(
            later.attempts[0].result,
            ServerAttemptResult::BinaryNotInstalled { .. }
        ),
        "{later:?}"
    );
    assert!(later.successful.is_empty());
    assert_eq!(
        fake_server_spawns(&pid_dir),
        0,
        "no spawn for a permanent failure"
    );
    assert_eq!(manager.active_client_count(), 0);
}

// ---------------------------------------------------------------------------
// Child-PID registry tests
//
// Regression: before v0.19.3, LSP child processes were orphaned when aft
// received SIGTERM/SIGINT (e.g. during e2e test cleanup or plugin restart),
// because the signal handler called `process::exit` directly without killing
// child processes. The shared `LspChildRegistry` exposes spawned PIDs to the
// signal handler so it can SIGKILL them before exiting.
// ---------------------------------------------------------------------------

#[test]
fn spawned_lsp_child_is_tracked_in_registry() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let registry = LspChildRegistry::new();
    let mut manager = LspManager::new();
    manager.set_child_registry(registry.clone());
    manager.override_binary(ServerKind::Rust, fake_server_path());

    assert!(
        registry.pids().is_empty(),
        "registry should start empty before any spawn"
    );

    let keys = crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&main_rs)
    });
    assert_eq!(keys.len(), 1);
    assert_eq!(manager.active_client_count(), 1);

    let tracked = registry.pids();
    assert_eq!(
        tracked.len(),
        1,
        "registry should contain exactly one PID after one spawn, got {tracked:?}"
    );
}

#[test]
fn shutdown_all_untracks_pids_from_registry() {
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    let registry = LspChildRegistry::new();
    let mut manager = LspManager::new();
    manager.set_child_registry(registry.clone());
    manager.override_binary(ServerKind::Rust, fake_server_path());

    crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
        startup_manager.ensure_server_for_file_default(&main_rs)
    });
    assert_eq!(registry.pids().len(), 1);

    manager.shutdown_all();
    assert_eq!(manager.active_client_count(), 0);
    assert!(
        registry.pids().is_empty(),
        "graceful shutdown_all should untrack all PIDs"
    );
}

#[test]
fn dropping_manager_untracks_pids_from_registry() {
    // The Drop impl on LspClient must untrack its PID. This guards against
    // a subtle leak where the registry would grow unbounded across LspManager
    // recreations even though the actual child processes died correctly.
    let registry = LspChildRegistry::new();
    let (_temp_dir, main_rs, _lib_rs) = rust_fixture_files();
    {
        let mut manager = LspManager::new();
        manager.set_child_registry(registry.clone());
        manager.override_binary(ServerKind::Rust, fake_server_path());
        crate::test_helpers::settled_lsp(&mut manager, |startup_manager| {
            startup_manager.ensure_server_for_file_default(&main_rs)
        });
        assert_eq!(registry.pids().len(), 1);
    } // manager and its LspClients drop here

    assert!(
        registry.pids().is_empty(),
        "Drop on LspClient must untrack the PID even without graceful shutdown"
    );
}
