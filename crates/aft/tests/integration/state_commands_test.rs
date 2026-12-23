use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Barrier};

use aft::db::TrackedConnection as Connection;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use super::helpers::AftProcess;

fn configure(aft: &mut AftProcess, project: &Path, storage: &Path, harness: &str) {
    let response = aft.send(
        &json!({
            "id": format!("cfg-{harness}"),
            "command": "configure",
            "harness": harness,
            "project_root": project,
            "storage_dir": storage,
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "configure failed: {response:?}");
}

fn configured_aft(project: &Path, storage: &Path, harness: &str) -> AftProcess {
    let mut aft = AftProcess::spawn();
    configure(&mut aft, project, storage, harness);
    aft
}

fn set_state(aft: &mut AftProcess, key: &str, value: &str) -> Value {
    aft.send(
        &json!({
            "id": format!("set-{key}"),
            "command": "db_set_state",
            "params": { "key": key, "value": value },
        })
        .to_string(),
    )
}

fn get_state(aft: &mut AftProcess, key: &str) -> Value {
    aft.send(
        &json!({
            "id": format!("get-{key}"),
            "command": "db_get_state",
            "params": { "key": key },
        })
        .to_string(),
    )
}

fn set_host_state(aft: &mut AftProcess, key: &str, value: &str) -> Value {
    aft.send(
        &json!({
            "id": format!("set-host-{key}"),
            "command": "db_set_host_state",
            "params": { "key": key, "value": value },
        })
        .to_string(),
    )
}

fn get_host_state(aft: &mut AftProcess, key: &str) -> Value {
    aft.send(
        &json!({
            "id": format!("get-host-{key}"),
            "command": "db_get_host_state",
            "params": { "key": key },
        })
        .to_string(),
    )
}

fn db(storage: &Path) -> Connection {
    aft::db::open(&storage.join("aft.db")).expect("open aft.db")
}

fn harness_state_value(storage: &Path, harness: &str, key: &str) -> Option<String> {
    db(storage)
        .query_row(
            "SELECT value FROM harness_state WHERE harness = ?1 AND key = ?2",
            params![harness, key],
            |row| row.get(0),
        )
        .optional()
        .expect("query harness_state")
}

fn host_state_value(storage: &Path, key: &str) -> Option<String> {
    db(storage)
        .query_row(
            "SELECT value FROM host_state WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .expect("query host_state")
}

#[test]
fn db_set_state_writes_to_db() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    let response = set_state(&mut aft, "foo", "bar");

    assert_eq!(response["success"], true, "set_state failed: {response:?}");
    assert_eq!(
        harness_state_value(storage.path(), "opencode", "foo"),
        Some("bar".into())
    );
    assert!(aft.shutdown().success());
}

#[test]
fn db_get_state_reads_from_db() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    assert_eq!(set_state(&mut aft, "foo", "bar")["success"], true);
    let response = get_state(&mut aft, "foo");

    assert_eq!(response["success"], true, "get_state failed: {response:?}");
    assert_eq!(response["value"], "bar");
    assert!(aft.shutdown().success());
}

#[test]
fn db_get_state_missing_returns_null() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    let response = get_state(&mut aft, "missing_key");

    assert_eq!(response["success"], true, "get_state failed: {response:?}");
    assert!(response["value"].is_null());
    assert!(aft.shutdown().success());
}

#[test]
fn db_set_state_dual_writes_known_keys_to_legacy_file() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    let response = set_state(&mut aft, "last_announced_version", "0.27.0");

    assert_eq!(response["success"], true, "set_state failed: {response:?}");
    let legacy = storage.path().join("opencode/last_announced_version");
    assert_eq!(fs::read_to_string(legacy).unwrap(), "0.27.0");
    assert!(aft.shutdown().success());
}

#[test]
fn db_set_state_unknown_key_no_legacy_file() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    let response = set_state(&mut aft, "random_test_key", "test_value");

    assert_eq!(response["success"], true, "set_state failed: {response:?}");
    assert_eq!(
        harness_state_value(storage.path(), "opencode", "random_test_key"),
        Some("test_value".into())
    );
    assert!(!storage.path().join("opencode/random_test_key").exists());
    assert!(aft.shutdown().success());
}

#[test]
fn db_get_state_fallback_to_legacy_file() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    fs::create_dir_all(storage.path().join("opencode")).unwrap();
    fs::write(
        storage.path().join("opencode/last_announced_version"),
        "0.26.5",
    )
    .unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    let response = get_state(&mut aft, "last_announced_version");

    assert_eq!(response["success"], true, "get_state failed: {response:?}");
    assert_eq!(response["value"], "0.26.5");
    assert!(aft.shutdown().success());
}

#[test]
fn db_get_state_repairs_root_scoped_notification_file() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    fs::write(storage.path().join("last_announced_version"), "0.26.5").unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    let response = get_state(&mut aft, "last_announced_version");

    assert_eq!(response["success"], true, "get_state failed: {response:?}");
    assert_eq!(response["value"], "0.26.5");
    assert!(!storage.path().join("last_announced_version").exists());
    assert_eq!(
        fs::read_to_string(storage.path().join("opencode/last_announced_version")).unwrap(),
        "0.26.5"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn db_set_state_atomic_legacy_write() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    let response = set_state(&mut aft, "last_announced_version", "0.27.0");

    assert_eq!(response["success"], true, "set_state failed: {response:?}");
    let harness_dir = storage.path().join("opencode");
    let tmp_files = fs::read_dir(harness_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
        .count();
    assert_eq!(tmp_files, 0);
    assert!(aft.shutdown().success());
}

#[test]
fn db_get_state_harness_isolation() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut opencode = configured_aft(project.path(), storage.path(), "opencode");
    assert_eq!(set_state(&mut opencode, "foo", "bar")["success"], true);
    assert!(opencode.shutdown().success());

    let mut pi = configured_aft(project.path(), storage.path(), "pi");
    let response = get_state(&mut pi, "foo");

    assert_eq!(response["success"], true, "get_state failed: {response:?}");
    assert!(response["value"].is_null());
    assert!(pi.shutdown().success());
}

#[test]
fn db_set_host_state_writes_to_db_and_legacy_file() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");

    let response = set_host_state(&mut aft, "trusted_filter_projects", "[\"X\"]");

    assert_eq!(
        response["success"], true,
        "set_host_state failed: {response:?}"
    );
    assert_eq!(
        host_state_value(storage.path(), "trusted_filter_projects"),
        Some("[\"X\"]".into())
    );
    assert_eq!(
        fs::read_to_string(storage.path().join("trusted-filter-projects.json")).unwrap(),
        "[\"X\"]"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn db_set_host_state_concurrent_insert() {
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft_a = configured_aft(project_a.path(), storage.path(), "opencode");
    let mut aft_b = configured_aft(project_b.path(), storage.path(), "pi");
    let barrier = Arc::new(Barrier::new(2));

    let barrier_a = barrier.clone();
    let thread_a = std::thread::spawn(move || {
        barrier_a.wait();
        let response = set_host_state(&mut aft_a, "alpha", "one");
        assert!(aft_a.shutdown().success());
        response
    });
    let barrier_b = barrier.clone();
    let thread_b = std::thread::spawn(move || {
        barrier_b.wait();
        let response = set_host_state(&mut aft_b, "beta", "two");
        assert!(aft_b.shutdown().success());
        response
    });

    let response_a = thread_a.join().unwrap();
    let response_b = thread_b.join().unwrap();
    assert_eq!(response_a["success"], true, "alpha: {response_a}");
    assert_eq!(response_b["success"], true, "beta: {response_b}");
    assert_eq!(
        host_state_value(storage.path(), "alpha"),
        Some("one".into())
    );
    assert_eq!(host_state_value(storage.path(), "beta"), Some("two".into()));
}

#[test]
fn db_get_host_state_no_harness_scoping() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut opencode = configured_aft(project.path(), storage.path(), "opencode");
    assert_eq!(
        set_host_state(&mut opencode, "alpha", "shared")["success"],
        true
    );
    assert!(opencode.shutdown().success());

    let mut pi = configured_aft(project.path(), storage.path(), "pi");
    let response = get_host_state(&mut pi, "alpha");

    assert_eq!(
        response["success"], true,
        "get_host_state failed: {response:?}"
    );
    assert_eq!(response["value"], "shared");
    assert!(pi.shutdown().success());
}

#[cfg(unix)]
#[test]
fn db_set_state_legacy_write_failure_does_not_fail_db_write() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let harness_dir = storage.path().join("opencode");
    fs::create_dir_all(&harness_dir).unwrap();
    let original_perms = fs::metadata(&harness_dir).unwrap().permissions();
    fs::set_permissions(&harness_dir, fs::Permissions::from_mode(0o500)).unwrap();

    let mut aft = configured_aft(project.path(), storage.path(), "opencode");
    let response = set_state(&mut aft, "last_announced_version", "0.27.0");

    fs::set_permissions(&harness_dir, original_perms).unwrap();
    assert_eq!(response["success"], true, "set_state failed: {response:?}");
    assert_eq!(
        harness_state_value(storage.path(), "opencode", "last_announced_version"),
        Some("0.27.0".into())
    );
    assert!(aft.shutdown().success());
}

// An exclusive rollback-journal lock prevents the deferred opener from switching to WAL.
// Use SQLite for the lock; touching database files directly can drop POSIX locks.
fn journal_lock(storage: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(storage.join("aft.db")).unwrap();
    conn.execute_batch("CREATE TABLE lock_fixture (id INTEGER); BEGIN EXCLUSIVE;")
        .unwrap();
    conn
}

#[test]
fn deferred_database_open_retries_journal_lock_until_release() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let lock = journal_lock(storage.path());
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(6));
        lock.execute_batch("ROLLBACK").unwrap();
    });
    let response = set_host_state(&mut aft, "after-lock", "yes");
    release.join().unwrap();
    assert_eq!(response["success"], true, "{response}");
    assert!(aft.shutdown().success());
}

#[test]
fn deferred_database_open_busy_exhaustion_retries_without_rebind() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let lock = journal_lock(storage.path());
    let mut aft = configured_aft(project.path(), storage.path(), "opencode");
    let start = std::time::Instant::now();
    let response = set_host_state(&mut aft, "after-lock", "yes");
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["retryable"], true, "{response}");
    assert_eq!(response["code"], "database_unavailable", "{response}");
    assert!(start.elapsed() >= std::time::Duration::from_secs(9));
    assert!(start.elapsed() < std::time::Duration::from_secs(15));
    lock.execute_batch("ROLLBACK").unwrap();
    let response = set_host_state(&mut aft, "after-lock", "yes");
    assert_eq!(response["success"], true, "{response}");
    assert!(aft.shutdown().success());
}

/// Saved root identity records under `storage`, parsed.
#[cfg(unix)]
fn saved_root_identities(storage: &Path) -> Vec<Value> {
    let Ok(entries) = fs::read_dir(storage.join("root-identities")) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .map(|path| serde_json::from_slice(&fs::read(path).unwrap()).unwrap())
        .collect()
}

// Unix only: the pin row must use the root spelling configure resolves, and
// fs::canonicalize returns a verbatim path on Windows.
#[cfg(unix)]
#[test]
fn locked_database_legacy_path_pin_binds_without_saving_then_honours_the_pin() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(project.path()).unwrap();
    // A repository with a commit: without the pin, a bind chooses its Git
    // identity, so honouring the path pin is observable.
    let git = |args: &[&str]| {
        let mut command = std::process::Command::new("git");
        crate::test_helpers::apply_hermetic_git_env(command.current_dir(&root));
        let output = command.args(args).output().expect("run git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "--quiet"]);
    git(&[
        "-c",
        "user.name=Identity Tests",
        "-c",
        "user.email=identity@example.invalid",
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        "initial",
    ]);
    {
        let mut database = db(storage.path());
        let spelling = root.display().to_string();
        aft::db::standing_roots::ensure_standing_root(
            &mut database,
            &aft::db::standing_roots::StandingRootRecord {
                literal_path: spelling.clone(),
                resolved_target: spelling,
                resolved_git_toplevel: None,
                scoped_relative_path: None,
            },
            &[aft::config::IndexKind::Search],
        )
        .unwrap();
    }
    // Rollback-journal mode, so an exclusive transaction also blocks readers.
    let lock = rusqlite::Connection::open(storage.path().join("aft.db")).unwrap();
    lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();

    let aft = configured_aft(&root, storage.path(), "opencode");
    assert!(aft.shutdown().success());
    assert_eq!(
        saved_root_identities(storage.path()),
        Vec::<Value>::new(),
        "an identity chosen while the pin is unreadable must not be saved"
    );
    assert!(
        !storage.path().join("cache-keys.json").exists(),
        "nor may it record a repository memo that would conflict with the pin"
    );

    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    let aft = configured_aft(&root, storage.path(), "opencode");
    assert!(aft.shutdown().success());
    let saved = saved_root_identities(storage.path());
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(saved[0]["identity"]["kind"], "path", "{saved:?}");
}

/// A git repository with one commit and one searchable file, optionally
/// pinned to its path identity by an older standing-root row, with aft.db held
/// by an exclusive transaction that also blocks readers.
#[cfg(unix)]
struct ProvisionalFixture {
    _project: tempfile::TempDir,
    storage: tempfile::TempDir,
    root: std::path::PathBuf,
    lock: rusqlite::Connection,
}

#[cfg(unix)]
fn provisional_fixture(path_pin: bool) -> ProvisionalFixture {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(project.path()).unwrap();
    fs::write(
        root.join("marker.rs"),
        "fn provisional_identity_marker() {}\n",
    )
    .unwrap();
    let git = |args: &[&str]| {
        let mut command = std::process::Command::new("git");
        crate::test_helpers::apply_hermetic_git_env(command.current_dir(&root));
        let output = command.args(args).output().expect("run git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "--quiet"]);
    git(&["add", "marker.rs"]);
    git(&[
        "-c",
        "user.name=Identity Tests",
        "-c",
        "user.email=identity@example.invalid",
        "commit",
        "--quiet",
        "-m",
        "initial",
    ]);
    {
        let mut database = db(storage.path());
        if path_pin {
            let spelling = root.display().to_string();
            aft::db::standing_roots::ensure_standing_root(
                &mut database,
                &aft::db::standing_roots::StandingRootRecord {
                    literal_path: spelling.clone(),
                    resolved_target: spelling,
                    resolved_git_toplevel: None,
                    scoped_relative_path: None,
                },
                &[aft::config::IndexKind::Search],
            )
            .unwrap();
        }
    }
    let lock = rusqlite::Connection::open(storage.path().join("aft.db")).unwrap();
    lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    ProvisionalFixture {
        _project: project,
        storage,
        root,
        lock,
    }
}

/// Names of the entries directly under `storage/<folder>`.
#[cfg(unix)]
fn entry_names(storage: &Path, folder: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(storage.join(folder)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[cfg(unix)]
const PROVISIONAL_REASON: &str =
    "identity provisional: aft.db was busy at bind; indexes start once the database is free";

#[cfg(unix)]
fn degraded_reasons(aft: &mut AftProcess) -> Vec<String> {
    let status = aft.send(&json!({ "id": "status", "command": "status" }).to_string());
    assert_eq!(status["success"], true, "{status}");
    status["degraded_reasons"]
        .as_array()
        .map(|reasons| {
            reasons
                .iter()
                .filter_map(|reason| reason.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Nothing keyed by any artifact identity exists yet: no index family, owner
/// manifest, retention binding, saved identity or legacy memo.
#[cfg(unix)]
fn assert_no_artifact_state(storage: &Path) {
    for folder in [
        "index",
        "semantic",
        "callgraph",
        "views",
        "artifact-owners",
        "retention/roots",
    ] {
        assert_eq!(
            entry_names(storage, folder),
            Vec::<String>::new(),
            "{folder} must stay empty while the identity is provisional"
        );
    }
    assert_eq!(saved_root_identities(storage), Vec::<Value>::new());
    assert!(!storage.join("cache-keys.json").exists());
}

/// The first history walk cannot finish; the second is gated until the
/// dispatcher proves that it can serve requests alongside the retry.
#[cfg(unix)]
#[test]
fn standalone_git_timeout_retries_off_dispatch_without_a_second_configure() {
    run_gated_git_retry(false);
}

#[cfg(unix)]
#[test]
fn standalone_shutdown_reaps_an_inflight_git_retry() {
    run_gated_git_retry(true);
}

#[cfg(unix)]
fn run_gated_git_retry(shutdown_early: bool) {
    let fixture = provisional_fixture(false);
    fixture.lock.execute_batch("ROLLBACK").unwrap();
    drop(fixture.lock);
    let storage = fixture.storage.path();
    let tools = tempfile::tempdir().unwrap();
    let gate = tools.path();
    let real_git = which::which("git").unwrap();
    crate::test_helpers::executable_cache::write_executable(
        &gate.join("git"),
        br#"#!/bin/sh
if [ "$2" = "$TEST_ROOT" ] && [ "$3" = rev-list ] && [ "$4" = --max-parents=0 ]; then
    echo "$$" >> "$GATE/walks"
    if mkdir "$GATE/first" 2>/dev/null; then exec sleep 60; fi
    : > "$GATE/retrying"
    tries=0
    while [ ! -f "$GATE/release" ]; do
        [ -d "$GATE" ] && [ "$tries" -lt 600 ] || exit 1
        sleep 0.1
        tries=$((tries + 1))
    done
fi
exec "$REAL_GIT" "$@"
"#,
    )
    .unwrap();
    let path = crate::test_helpers::prepend_path(&[gate.to_owned()]);
    let mut aft = AftProcess::spawn_with_env(&[
        ("PATH", &path),
        ("TEST_ROOT", fixture.root.as_os_str()),
        ("GATE", gate.as_os_str()),
        ("REAL_GIT", real_git.as_os_str()),
        ("AFT_TEST_DISABLE_FILE_WATCHER", std::ffi::OsStr::new("0")),
    ]);
    let response = aft.send_with_timeout(
        &json!({"id": "cfg", "command": "configure", "harness": "opencode",
            "project_root": fixture.root, "storage_dir": storage})
        .to_string(),
        RETRY_HANG_GUARD,
    );
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["project_root"], json!(fixture.root));
    assert!(response["warnings"].is_array());
    assert!(response["warnings_pending"].is_boolean());
    assert!(response["config_dropped_keys"].is_array());
    let deadline = std::time::Instant::now() + RETRY_HANG_GUARD;
    while !gate.join("retrying").exists() {
        assert!(std::time::Instant::now() < deadline, "no background walk");
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(degraded_reasons(&mut aft)
        .iter()
        .any(|r| r == aft::root_identity::key::bind_git::TIMED_OUT));
    for request in [
        json!({"id": "ping", "command": "ping"}),
        json!({"id": "read", "command": "read", "file": fixture.root.join("marker.rs")}),
    ] {
        let response = aft.send_with_timeout(&request.to_string(), RETRY_HANG_GUARD);
        assert_eq!(response["success"], true, "{response}");
    }
    assert_no_artifact_state(storage);
    assert!(entry_names(storage, "data").is_empty());
    if !shutdown_early {
        fs::write(gate.join("release"), "").unwrap();
        assert_eq!(wait_for_single_built_family(&mut aft, storage), "git");
        assert!(!degraded_reasons(&mut aft)
            .iter()
            .any(|r| r.starts_with("identity provisional")));
    }
    assert!(aft.shutdown().success());
    let walks = fs::read_to_string(gate.join("walks")).unwrap();
    assert_eq!(walks.lines().count(), 2, "a bind or checkout walked again");
    for pid in walks.lines() {
        assert!(
            !aft_inspect::process::is_process_alive(pid.parse().unwrap()),
            "Git child {pid} still running"
        );
    }
}

#[cfg(unix)]
#[test]
fn unreadable_git_bind_serves_tools_without_saving_an_identity_and_retries() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(project.path()).unwrap();
    let source = root.join("marker.rs");
    fs::write(&source, "pub fn unreadable_git_marker() {}\n").unwrap();
    let real_git = which::which("git").unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec!["add", "marker.rs"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--quiet",
            "-m",
            "initial",
        ],
    ] {
        let mut command = std::process::Command::new(&real_git);
        crate::test_helpers::apply_hermetic_git_env(&mut command);
        assert!(command
            .current_dir(&root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    // Ask real Git to treat the fixture as owned by another user, using a
    // private Git config so trusting the fixture cannot affect other repos.
    let trust = storage.path().join("gitconfig");
    fs::write(&trust, "[safe]\n\tdirectory =\n").unwrap();
    let mut aft = AftProcess::spawn_with_env(&[
        ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1".as_ref()),
        ("GIT_CONFIG_GLOBAL", trust.as_os_str()),
        ("GIT_CONFIG_NOSYSTEM", "1".as_ref()),
        ("GIT_CONFIG_PARAMETERS", "".as_ref()),
        ("GIT_CONFIG_COUNT", "0".as_ref()),
    ]);
    let bind = json!({
        "id": "cfg", "command": "configure", "harness": "opencode",
        "project_root": root, "storage_dir": storage.path(),
        "config": super::helpers::user_config(json!({
            "indexes": {"trigram": true, "semantic": true, "callgraph": true},
        }))
    });
    let response = aft.send(&bind.to_string());
    assert_eq!(
        response["success"], true,
        "unreadable Git must not prevent binding: {response}"
    );
    let reasons = degraded_reasons(&mut aft).join("; ");
    assert!(reasons.contains("git_identity_unavailable"), "{reasons}");
    assert!(reasons.contains("dubious ownership"), "{reasons}");
    assert!(
        reasons.contains("git config --global --add safe.directory"),
        "{reasons}"
    );
    assert!(reasons.contains(&root.display().to_string()), "{reasons}");
    for request in [
        json!({"id": "read", "command": "read", "file": source}),
        json!({"id": "outline", "command": "outline", "file": source}),
        json!({"id": "zoom", "command": "zoom", "file": source, "symbols": "unreadable_git_marker"}),
        json!({"id": "edit", "command": "tool_call", "name": "edit", "arguments": {"path": source, "edits": [{"oldString": "pub fn", "newString": "// edited\npub fn"}]}}),
        json!({"id": "bash", "command": "bash", "params": {"command": "printf unreadable_git_marker"}}),
    ] {
        let response = aft.send(&request.to_string());
        assert_eq!(response["success"], true, "{request}: {response}");
    }
    assert!(fs::read_to_string(&source)
        .unwrap()
        .starts_with("// edited\n"));
    let grep = aft.send(
        &json!({"id": "grep", "command": "grep", "pattern": "unreadable_git_marker"}).to_string(),
    );
    assert_eq!(grep["success"], true, "{grep}");
    assert_eq!(grep["fallback"], "filesystem", "{grep}");
    assert_index_unavailable(&grep["index"]["trigram"]);
    assert_git_unavailable_text(&grep);
    let glob = aft.send(&json!({"id": "glob", "command": "glob", "pattern": "*.rs"}).to_string());
    assert_eq!(glob["success"], true, "{glob}");
    assert_index_unavailable(&glob["index"]["trigram"]);
    assert_git_unavailable_text(&glob);
    let search_request = json!({"id": "search", "command": "semantic_search", "query": "unreadable_git_marker", "top_k": 5});
    let search = aft.send(&search_request.to_string());
    assert_eq!(search["success"], true, "{search}");
    assert_git_unavailable_text(&search);
    for lane in ["trigram", "semantic"] {
        assert_index_unavailable(&search["lanes"][lane]);
    }
    assert_eq!(
        search["enrichment"]["code"], "callgraph_unavailable",
        "{search}"
    );
    assert_index_unavailable(&search["enrichment"]["index"]);
    let callers_request = json!({"id": "callers", "command": "callers", "file": source, "symbol": "unreadable_git_marker"});
    let callers = aft.send(&callers_request.to_string());
    assert_eq!(callers["code"], "callgraph_unavailable", "{callers}");
    assert_index_unavailable(&callers["index"]["callgraph"]);
    let message = callers["message"].as_str().unwrap_or_default();
    assert!(message.contains("dubious ownership"), "{callers}");
    assert!(!message.contains("enable it"), "{callers}");
    let zoom = aft.send(&json!({"id": "zoom-graph", "command": "zoom", "file": source, "symbol": "unreadable_git_marker", "callgraph": true}).to_string());
    assert_eq!(zoom["success"], true, "{zoom}");
    assert_eq!(zoom["callgraph"]["code"], "callgraph_unavailable", "{zoom}");
    assert_index_unavailable(&zoom["callgraph"]["index"]);
    let inspect = aft.send(
        &json!({"id": "inspect", "command": "inspect", "sections": ["dead_code"]}).to_string(),
    );
    assert_eq!(inspect["success"], true, "{inspect}");
    let dead_code = &inspect["summary"]["dead_code"];
    assert_eq!(dead_code["code"], "callgraph_unavailable", "{inspect}");
    assert_index_unavailable(&dead_code["index"]);
    let text = inspect["text"].as_str().unwrap();
    assert!(text.starts_with("PARTIAL: "), "{text}");
    assert!(
        text.lines().any(|line| line
            == "- Dead code: no result for this project (Git can't read the repository: dubious ownership)."),
        "{text}"
    );
    assert!(!text.contains("enable it"), "{text}");
    let status_request = json!({ "id": "status", "command": "status" });
    let status = aft.send(&status_request.to_string());
    for index in ["search_index", "semantic_index", "callgraph_store"] {
        assert_index_unavailable(&status[index]);
    }
    let rendered = aft_tools::subc_format::format_response(
        "status",
        &aft::protocol::Response::success("status", status),
        false,
    );
    let indexes = rendered
        .lines()
        .find(|line| line.starts_with("indexes: "))
        .unwrap_or_default();
    assert!(
        indexes.contains("search unavailable (git_identity_unavailable)"),
        "{rendered}"
    );
    assert!(indexes.contains("semantic unavailable"), "{rendered}");
    assert!(
        indexes.contains("callgraph unavailable (git_identity_unavailable)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("DEGRADED: identity provisional: git_identity_unavailable:")
            && rendered.contains("dubious ownership"),
        "{rendered}"
    );
    assert_no_artifact_state(storage.path());
    assert!(entry_names(storage.path(), "data").is_empty());

    let mut off = bind.clone();
    off["config"] = super::helpers::user_config(json!({
        "indexes": {"trigram": false, "semantic": false, "callgraph": false},
    }));
    let response = aft.send(&off.to_string());
    assert_eq!(response["success"], true, "{response}");
    let callers = aft.send(&callers_request.to_string());
    assert_eq!(callers["code"], "callgraph_off", "{callers}");
    let search = aft.send(&search_request.to_string());
    for lane in ["trigram", "semantic"] {
        assert_eq!(search["lanes"][lane]["status"], "off", "{search}");
    }
    let status = aft.send(&status_request.to_string());
    assert_eq!(status["search_index"]["status"], "off", "{status}");
    assert_eq!(status["callgraph_store"]["status"], "off", "{status}");
    assert_eq!(status["semantic_index"]["status"], "disabled", "{status}");
    assert_no_artifact_state(storage.path());

    let mut command = std::process::Command::new(real_git);
    crate::test_helpers::apply_hermetic_git_env(&mut command);
    assert!(command
        .args(["config", "--file"])
        .arg(trust)
        .args(["--add", "safe.directory"])
        .arg(&root)
        .status()
        .unwrap()
        .success());
    let response = aft.send(&bind.to_string());
    assert_eq!(response["success"], true, "{response}");
    assert!(!degraded_reasons(&mut aft)
        .join("; ")
        .contains("git_identity_unavailable"));
    assert_eq!(
        wait_for_single_built_family(&mut aft, storage.path()),
        "git"
    );
    assert!(aft.shutdown().success());
}

#[cfg(unix)]
fn assert_index_unavailable(index: &Value) {
    assert_eq!(index["status"], "unavailable", "{index}");
    let reason = index["reason"].as_str().unwrap_or_default();
    let detail = index["error"].as_str().unwrap_or(reason);
    assert!(reason.contains("git_identity_unavailable"), "{index}");
    assert!(detail.contains("dubious ownership"), "{index}");
    assert!(!detail.contains("enable it"), "{index}");
}

#[cfg(unix)]
fn assert_git_unavailable_text(response: &Value) {
    let text = response["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("unavailable") && text.contains("dubious ownership"),
        "{response}"
    );
    assert!(!text.contains("enable it"), "{response}");
}

/// After a finalizing bind, wait until the index store has built exactly one
/// family for the root under `data/<family>` and grep answers from it, and
/// return the root's saved identity kind. The index is built by the first
/// lexical query, not during configure maintenance of the stdin/stdout
/// process these tests spawn, so each wait round sends a grep.
#[cfg(unix)]
fn wait_for_single_built_family(aft: &mut AftProcess, storage: &Path) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let grep = aft
            .send(&json!({"id": "build-lexical", "command": "grep", "pattern": "fn"}).to_string());
        assert_eq!(grep["success"], true, "{grep}");
        let families = entry_names(storage, "data");
        assert!(
            families.len() <= 1,
            "one folder must build one index family: {families:?}"
        );
        if families.len() == 1 && grep["index_status"] == "Ready" {
            let saved = saved_root_identities(storage);
            assert_eq!(saved.len(), 1, "{saved:?}");
            return saved[0]["identity"]["kind"].as_str().unwrap().to_string();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no index was built after the finalizing bind: families={families:?} grep={grep}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(unix)]
fn provisional_bind_then_finalize(path_pin: bool) -> String {
    let fixture = provisional_fixture(path_pin);
    let storage = fixture.storage.path();
    let mut aft = configured_aft(&fixture.root, storage, "opencode");
    assert!(
        degraded_reasons(&mut aft).contains(&PROVISIONAL_REASON.to_string()),
        "status must name the provisional identity"
    );
    let grep = aft.send(
        &json!({
            "id": "grep",
            "command": "grep",
            "pattern": "provisional_identity_marker",
        })
        .to_string(),
    );
    assert_eq!(grep["success"], true, "{grep}");
    assert!(
        grep.to_string().contains("marker.rs"),
        "grep must answer through the unindexed fallback: {grep}"
    );
    assert_ne!(
        grep["index_status"], "Ready",
        "grep must not claim an index: {grep}"
    );
    assert_eq!(grep["fallback"], "filesystem", "{grep}");
    assert_eq!(
        grep["index"]["trigram"]["reason"], "identity_provisional",
        "grep must disclose why its index is off: {grep}"
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_no_artifact_state(storage);

    fixture.lock.execute_batch("ROLLBACK").unwrap();
    drop(fixture.lock);
    // The same bind again, from the same session: it must not take the
    // equivalent-configure shortcut, so it reads the pin and finalizes.
    configure(&mut aft, &fixture.root, storage, "opencode");
    assert!(
        !degraded_reasons(&mut aft).contains(&PROVISIONAL_REASON.to_string()),
        "a finalizing bind clears the provisional reason"
    );
    let kind = wait_for_single_built_family(&mut aft, storage);
    assert!(aft.shutdown().success());
    kind
}

#[cfg(unix)]
#[test]
fn provisional_identity_with_a_path_pin_finalizes_to_the_path_key_at_the_next_bind() {
    assert_eq!(provisional_bind_then_finalize(true), "path");
}

#[cfg(unix)]
#[test]
fn provisional_identity_without_a_pin_finalizes_to_the_git_key_at_the_next_bind() {
    assert_eq!(provisional_bind_then_finalize(false), "git");
}

/// The bind that found aft.db busy is the only bind: once the database is
/// free, the background retry settles the identity and builds the index.
#[cfg(unix)]
#[test]
fn provisional_identity_settles_without_a_second_bind_once_aft_db_frees() {
    let fixture = provisional_fixture(false);
    let storage = fixture.storage.path();
    let mut aft = configured_aft(&fixture.root, storage, "opencode");
    assert!(
        degraded_reasons(&mut aft).contains(&PROVISIONAL_REASON.to_string()),
        "status must name the provisional identity"
    );
    fixture.lock.execute_batch("ROLLBACK").unwrap();
    drop(fixture.lock);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let reasons = degraded_reasons(&mut aft);
        if !reasons
            .iter()
            .any(|reason| reason.starts_with("identity provisional"))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the identity never settled after aft.db became free: {reasons:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(wait_for_single_built_family(&mut aft, storage), "git");
    assert!(aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn provisional_identity_search_answers_through_the_unindexed_fallback() {
    let fixture = provisional_fixture(true);
    let mut aft = configured_aft(&fixture.root, fixture.storage.path(), "opencode");
    let search = aft.send(
        &json!({
            "id": "search",
            "command": "semantic_search",
            "query": "provisional_identity_marker",
            "top_k": 5,
        })
        .to_string(),
    );
    assert_eq!(search["success"], true, "{search}");
    assert!(
        search.to_string().contains("marker.rs"),
        "search must answer through the unindexed fallback: {search}"
    );
    assert!(
        search.to_string().contains("identity provisional"),
        "search must disclose why its indexes are off: {search}"
    );
    assert_no_artifact_state(fixture.storage.path());
    drop(fixture.lock);
    assert!(aft.shutdown().success());
}

const RETRY_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

struct StandaloneDatabaseRetryFixture {
    aft: AftProcess,
    lock: rusqlite::Connection,
    listener: tokio::net::TcpListener,
    readable: std::path::PathBuf,
    busy_message: String,
    _project: tempfile::TempDir,
    _storage: tempfile::TempDir,
}

impl StandaloneDatabaseRetryFixture {
    async fn park_retry(&mut self) -> tokio::net::TcpStream {
        self.aft.send_silent(&json!({"id": "retry-held", "command": "db_set_host_state", "params": {"key": "retry", "value": "no"}}).to_string());
        let (gate, _) = tokio::time::timeout(RETRY_HANG_GUARD, self.listener.accept())
            .await
            .expect("the SQLite reopen did not enter its test barrier")
            .unwrap();
        gate
    }
}

async fn standalone_database_retry_fixture() -> StandaloneDatabaseRetryFixture {
    standalone_database_retry_fixture_with_gate("AFT_TEST_SINGLE_ATTEMPT_GATE").await
}

async fn standalone_database_retry_fixture_with_gate(gate: &str) -> StandaloneDatabaseRetryFixture {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let readable = project.path().join("readable.txt");
    fs::write(&readable, "available during database contention\n").unwrap();
    let lock = journal_lock(storage.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let mut aft = AftProcess::spawn_with_env(&[(gate, address.as_ref())]);
    configure(&mut aft, project.path(), storage.path(), "opencode");
    let exhausted = set_host_state(&mut aft, "initial", "no");
    assert_eq!(exhausted["retryable"], true, "{exhausted}");
    assert_eq!(exhausted["code"], "database_unavailable", "{exhausted}");
    let busy_message = exhausted["message"]
        .as_str()
        .unwrap_or_else(|| panic!("missing refusal message: {exhausted}"));
    assert!(
        busy_message
            .starts_with("Project persistence is busy after bounded initialization retries: "),
        "{exhausted}"
    );
    assert!(
        busy_message.contains("sqlite PRAGMA journal_mode=WAL: database is locked."),
        "{exhausted}"
    );
    assert!(
        busy_message.ends_with(
            "Retry the tool shortly; no rebind is needed. No tool operation was performed."
        ),
        "{exhausted}"
    );

    StandaloneDatabaseRetryFixture {
        aft,
        lock,
        listener,
        readable,
        busy_message: busy_message.to_owned(),
        _project: project,
        _storage: storage,
    }
}

fn next_retry_response(aft: &mut AftProcess, id: &str) -> Value {
    next_retry_response_before(aft, id, std::time::Instant::now() + RETRY_HANG_GUARD)
}

fn next_retry_response_before(
    aft: &mut AftProcess,
    id: &str,
    deadline: std::time::Instant,
) -> Value {
    loop {
        let response = deadline
            .checked_duration_since(std::time::Instant::now())
            .and_then(|remaining| aft.try_read_next_timeout(remaining))
            .unwrap_or_else(|| {
                panic!("standalone request {id} did not answer (pid {})", aft.pid())
            });
        if response["id"].is_string() {
            assert_eq!(response["id"], id, "{response}");
            return response;
        }
    }
}

#[tokio::test]
async fn standalone_database_retry_does_not_block_read_only_requests() {
    use tokio::io::AsyncWriteExt;

    let mut fixture = standalone_database_retry_fixture().await;
    let mut gate = fixture.park_retry().await;
    // Both the reopen barrier and the real SQLite lock remain held. Send
    // status first so its compression lookup cannot delay the queued read.
    fixture
        .aft
        .send_silent(&json!({"id": "status-held", "command": "status"}).to_string());
    fixture.aft.send_silent(
        &json!({"id": "read-held", "command": "read", "file": fixture.readable}).to_string(),
    );
    let status = next_retry_response(&mut fixture.aft, "status-held");
    assert_eq!(status["success"], true, "{status}");
    assert_eq!(status["compression"]["stale"], true, "{status}");
    let read = next_retry_response(&mut fixture.aft, "read-held");
    assert_eq!(read["success"], true, "{read}");
    assert!(read["content"]
        .as_str()
        .unwrap()
        .contains("available during database contention"));

    let write = json!({"id": "set-host-released", "command": "db_set_host_state", "params": {"key": "released", "value": "yes"}}).to_string();
    fixture.aft.send_silent(&write);
    let early = next_retry_response(&mut fixture.aft, "set-host-released");
    assert_eq!(early["success"], false, "{early}");
    assert_eq!(early["code"], "database_initializing", "{early}");
    assert_eq!(early["retryable"], true, "{early}");

    gate.write_u8(1).await.unwrap();
    let retry = next_retry_response(&mut fixture.aft, "retry-held");
    assert_eq!(retry["success"], false, "{retry}");
    assert_eq!(retry["retryable"], true, "{retry}");
    assert_eq!(retry["code"], "database_unavailable", "{retry}");
    assert_eq!(retry["message"], fixture.busy_message, "{retry}");
    fixture.lock.execute_batch("ROLLBACK").unwrap();

    // Releasing SQLite's lock does not publish an open handle. The background
    // configure that settles the root's identity can also supersede a reopen.
    // Only retry a refusal that guarantees the write did not run.
    let deadline = std::time::Instant::now() + RETRY_HANG_GUARD;
    loop {
        fixture.aft.send_silent(&write);
        let released = next_retry_response_before(&mut fixture.aft, "set-host-released", deadline);
        if released["success"] == true {
            break;
        }
        assert_eq!(released["success"], false, "{released}");
        assert_eq!(released["code"], "database_initializing", "{released}");
        assert_eq!(released["retryable"], true, "{released}");
        assert!(std::time::Instant::now() < deadline, "{released}");
    }
    assert!(fixture.aft.shutdown().success());
}

#[tokio::test]
async fn standalone_cancel_does_not_claim_an_available_database_retry() {
    use tokio::io::AsyncWriteExt;

    let mut fixture = standalone_database_retry_fixture().await;
    // The failed open is eligible for a retry, but a cancel only consults the
    // transport's pending requests. Its target already answered, so this must
    // return cancelled=false without claiming the reopen.
    fixture.aft.send_silent(
        &json!({"id": "cancel-complete", "command": "cancel_request", "params": {"id": "set-host-initial"}})
            .to_string(),
    );
    let cancel = next_retry_response(&mut fixture.aft, "cancel-complete");
    assert_eq!(cancel["success"], true, "{cancel}");
    assert_eq!(cancel["cancelled"], false, "{cancel}");
    assert_eq!(cancel["request_id"], "set-host-initial", "{cancel}");

    let mut gate = fixture.park_retry().await;
    gate.write_u8(1).await.unwrap();
    let retry = next_retry_response(&mut fixture.aft, "retry-held");
    assert_eq!(retry["code"], "database_unavailable", "{retry}");
    assert!(fixture.aft.shutdown().success());
}

#[tokio::test]
async fn standalone_database_retry_can_cancel_the_parked_request() {
    use tokio::io::AsyncWriteExt;

    let mut fixture = standalone_database_retry_fixture().await;
    let mut gate = fixture.park_retry().await;
    fixture.aft.send_silent(
        &json!({"id": "cancel", "command": "cancel_request", "params": {"id": "retry-held"}})
            .to_string(),
    );
    let terminal = next_retry_response(&mut fixture.aft, "retry-held");
    assert_eq!(terminal["code"], "request_cancelled", "{terminal}");
    let cancel = next_retry_response(&mut fixture.aft, "cancel");
    assert_eq!(cancel["cancelled"], true, "{cancel}");
    gate.write_u8(1).await.unwrap();
    assert!(fixture.aft.shutdown().success());
}

#[tokio::test]
async fn standalone_database_retry_cannot_replay_after_reconfigure() {
    use tokio::io::AsyncWriteExt;

    let mut fixture = standalone_database_retry_fixture().await;
    let mut gate = fixture.park_retry().await;
    let other_project = tempfile::tempdir().unwrap();
    let other_storage = tempfile::tempdir().unwrap();
    fixture.aft.send_silent(
        &json!({
            "id": "reconfigure",
            "command": "configure",
            "harness": "pi",
            "project_root": other_project.path(),
            "storage_dir": other_storage.path(),
        })
        .to_string(),
    );
    let configured = next_retry_response(&mut fixture.aft, "reconfigure");
    assert_eq!(configured["success"], true, "{configured}");
    gate.write_u8(1).await.unwrap();
    let stale = next_retry_response(&mut fixture.aft, "retry-held");
    assert_eq!(stale["code"], "database_initializing", "{stale}");
    assert_eq!(stale["retryable"], true, "{stale}");
    let state = get_host_state(&mut fixture.aft, "retry");
    assert_eq!(state["success"], true, "{state}");
    assert!(state["value"].is_null(), "{state}");
    assert!(fixture.aft.shutdown().success());
}

#[tokio::test]
async fn standalone_database_retry_cannot_replace_newer_handle() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut fixture =
        standalone_database_retry_fixture_with_gate("AFT_TEST_BEFORE_RETRY_APP_OPEN_GATE").await;
    let mut gate = fixture.park_retry().await;

    // The old retry has checked its epoch, but does not yet hold the App slot.
    // Commit a new configure and prove its database is already ready.
    let second_project = tempfile::tempdir().unwrap();
    let second_storage = tempfile::tempdir().unwrap();
    configure(
        &mut fixture.aft,
        second_project.path(),
        second_storage.path(),
        "pi",
    );
    let superseded = next_retry_response(&mut fixture.aft, "retry-held");
    assert_eq!(superseded["code"], "database_initializing", "{superseded}");
    let write = set_host_state(&mut fixture.aft, "epoch-owner", "new-storage");
    assert_eq!(write["success"], true, "{write}");

    // Keep the old database locked until the retry is parked and superseded.
    // Unlock before resuming it so SQLite contention cannot mask a stale swap.
    fixture.lock.execute_batch("ROLLBACK").unwrap();
    gate.write_u8(1).await.unwrap();
    let mut byte = [0];
    let bytes = tokio::time::timeout(RETRY_HANG_GUARD, gate.read(&mut byte))
        .await
        .expect("the superseded reopen did not finish")
        .unwrap();
    assert_eq!(
        bytes, 0,
        "the reopen signals completion by closing its socket"
    );

    // This key has no legacy-file fallback. Only the current App handle can
    // read it, regardless of which configure epoch reported readiness.
    let read = get_host_state(&mut fixture.aft, "epoch-owner");
    assert_eq!(read["value"], "new-storage", "{read}");
    assert!(fixture.aft.shutdown().success());
}
