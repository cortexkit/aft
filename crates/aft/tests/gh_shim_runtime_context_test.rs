#![cfg(unix)]

#[path = "helpers/mod.rs"]
mod test_helpers;

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use ring::signature::Ed25519KeyPair;
use serde_json::{json, Value};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};

// Protocol 0.34 route opens are version-gated before sending. The connected
// governance stand-in must advertise daemon 0.39.0 so its delay and reply scripts
// exercise governance behavior rather than the local compatibility refusal.
const FAKE_DAEMON_VERSION: &str = "0.39.0";
use subc_transport::{DAEMON_ID_LEN, KEY_LEN};

const DEV_MANIFEST_SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];

fn aft_binary() -> PathBuf {
    crate::test_helpers::aft_binary::source_binary()
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_secs()
}

fn write_manifest_value(state_home: &Path, now: u64, mut manifest: Value, manifest_version: u64) {
    manifest["manifest_version"] = json!(manifest_version);
    manifest["issued_at_unix_secs"] = json!(now);
    let manifest_bytes = serde_json::to_vec(&manifest).expect("serialize fresh manifest");
    let key = Ed25519KeyPair::from_seed_unchecked(&DEV_MANIFEST_SEED).expect("build test key");
    let envelope = json!({
        "artifact_id": "gh-routing-manifest",
        "envelope_version": 2,
        "key_id": "21fe31dfa154a261",
        "fetched_at_unix_secs": now,
        "signature": base64::engine::general_purpose::STANDARD.encode(key.sign(&manifest_bytes).as_ref()),
        "manifest_bytes": String::from_utf8(manifest_bytes).expect("manifest fixture is UTF-8"),
    });
    let manifest_path = state_home.join("cortexkit/aft/gh-shim/gh-routing-manifest.json");
    test_helpers::write_gh_fixture_pin(manifest_path.parent().unwrap(), &key, now);
    fs::write(
        manifest_path,
        serde_json::to_vec(&envelope).expect("serialize manifest envelope"),
    )
    .expect("write manifest envelope");
}

fn write_fresh_manifest_from_fixture(
    state_home: &Path,
    now: u64,
    fixture: &str,
    manifest_version: u64,
) {
    let manifest: Value = serde_json::from_str(fixture).expect("parse manifest fixture");
    write_manifest_value(state_home, now, manifest, manifest_version);
}

fn write_fresh_v10_admin_manifest(state_home: &Path, now: u64) {
    let mut manifest: Value =
        serde_json::from_str(include_str!("fixtures/gh_shim/v10-manifest.json"))
            .expect("parse v10 manifest fixture");
    let admin = manifest["tiers"]["admin"]
        .as_array_mut()
        .expect("v10 admin tier");
    for tuple in ["run rerun", "run cancel"] {
        admin.push(json!({
            "tuple": tuple,
            "platform": ["macos", "linux"]
        }));
    }
    write_manifest_value(state_home, now, manifest, 10);
}

fn write_fresh_manifest(state_home: &Path, now: u64) {
    write_fresh_manifest_from_fixture(
        state_home,
        now,
        include_str!("fixtures/gh_shim/initial-manifest-v1.json"),
        1,
    );
}

fn write_fresh_v9_manifest(state_home: &Path, now: u64) {
    write_fresh_manifest_from_fixture(
        state_home,
        now,
        include_str!("fixtures/gh_shim/v9-manifest.json"),
        9,
    );
}

fn write_fresh_v10_manifest(state_home: &Path, now: u64, manifest_version: u64) {
    write_fresh_manifest_from_fixture(
        state_home,
        now,
        include_str!("fixtures/gh_shim/v10-manifest.json"),
        manifest_version,
    );
}

fn write_fresh_v11_manifest(state_home: &Path, now: u64) {
    write_fresh_manifest_from_fixture(
        state_home,
        now,
        include_str!("fixtures/gh_shim/v11-manifest.json"),
        11,
    );
}

fn write_fresh_v12_manifest(state_home: &Path, now: u64) {
    write_fresh_manifest_from_fixture(
        state_home,
        now,
        include_str!("fixtures/gh_shim/v12-manifest.json"),
        12,
    );
}

fn write_fresh_v13_manifest(state_home: &Path, now: u64) {
    let mut manifest: Value =
        serde_json::from_str(include_str!("fixtures/gh_shim/v12-manifest.json"))
            .expect("parse v12 manifest fixture");
    let admin = manifest["tiers"]["admin"]
        .as_array_mut()
        .expect("v13 admin tier");
    for tuple in ["release edit", "release upload"] {
        admin.push(json!({
            "tuple": tuple,
            "platform": ["macos", "linux"]
        }));
    }
    write_manifest_value(state_home, now, manifest, 13);
}

fn write_fresh_s2_manifest(state_home: &Path, now: u64) {
    write_fresh_manifest_from_fixture(
        state_home,
        now,
        include_str!("fixtures/gh_shim/s2-manifest-v1.json"),
        1,
    );
}

fn write_fresh_r3_cache(state_home: &Path, now: u64) {
    write_fresh_r3_cache_for_manifest(state_home, now, 1);
}

fn write_fresh_r3_cache_for_manifest(state_home: &Path, now: u64, manifest_version: u64) {
    write_fresh_r3_cache_for_repository(state_home, now, manifest_version, "cortexkit/aft");
}

fn write_fresh_r3_cache_for_repository(
    state_home: &Path,
    now: u64,
    manifest_version: u64,
    repository: &str,
) {
    let rung_path = state_home.join("cortexkit/aft/gh-shim/rung-cache.json");
    fs::create_dir_all(rung_path.parent().expect("rung cache parent"))
        .expect("create shim state directory");
    fs::write(
        rung_path,
        serde_json::to_vec(&json!({
            "rung": "R3",
            "as_of_unix_secs": now,
            "recorded_by_repo_key": repository,
            "last_reachable_unix_secs": now,
            "inputs": {
                "connection_file": "ready",
                "catalog_gh_route": "ready",
                "agent_binding": "ready",
                "manifest": "ready",
                "agent_credentials_present": "absent"
            },
            "manifest_version": manifest_version
        }))
        .expect("serialize R3 rung cache"),
    )
    .expect("write R3 rung cache");
}

fn write_recently_reachable_r3_cache(state_home: &Path, now: u64, age_secs: u64) {
    let rung_path = state_home.join("cortexkit/aft/gh-shim/rung-cache.json");
    fs::create_dir_all(rung_path.parent().expect("rung cache parent"))
        .expect("create shim state directory");
    let timestamp = now.saturating_sub(age_secs);
    fs::write(
        rung_path,
        serde_json::to_vec(&json!({
            "rung": "R3",
            "as_of_unix_secs": timestamp,
            "recorded_by_repo_key": "cortexkit/aft",
            "last_reachable_unix_secs": timestamp,
            "inputs": {
                "connection_file": "ready",
                "catalog_gh_route": "ready",
                "agent_binding": "ready",
                "manifest": "ready",
                "agent_credentials_present": "absent"
            },
            "manifest_version": 1
        }))
        .expect("serialize R3 rung cache"),
    )
    .expect("write R3 rung cache");
}

fn write_fresh_ambient_credentials_r2_cache(state_home: &Path, now: u64) {
    let rung_path = state_home.join("cortexkit/aft/gh-shim/rung-cache.json");
    fs::create_dir_all(rung_path.parent().expect("rung cache parent"))
        .expect("create shim state directory");
    fs::write(
        rung_path,
        serde_json::to_vec(&json!({
            "rung": "R2",
            "as_of_unix_secs": now,
            "recorded_by_repo_key": "cortexkit/aft",
            "inputs": {
                "connection_file": "ready",
                "agent_credentials_present": "env:GH_TOKEN",
                "catalog_holder": "prefrontal"
            },
            "manifest_version": 1
        }))
        .expect("serialize ambient-credential R2 rung cache"),
    )
    .expect("write ambient-credential R2 rung cache");
}

fn write_invalid_manifest(state_home: &Path, now: u64) {
    write_fresh_manifest(state_home, now);
    let manifest_path = state_home.join("cortexkit/aft/gh-shim/gh-routing-manifest.json");
    let mut envelope: Value =
        serde_json::from_slice(&fs::read(&manifest_path).expect("read manifest envelope"))
            .expect("parse manifest envelope");
    envelope["key_id"] = json!("gh-routing-untrusted-test-key");
    fs::write(
        manifest_path,
        serde_json::to_vec(&envelope).expect("serialize invalid manifest envelope"),
    )
    .expect("write invalid manifest envelope");
}

fn write_dead_connection_file(root: &Path) -> PathBuf {
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a loopback port");
    let port = listener
        .local_addr()
        .expect("read reserved loopback address")
        .port();
    drop(listener);

    let path = root.join("subc-connection.json");
    let connection = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: None,
        endpoints: vec![Endpoint {
            host: "127.0.0.1".to_string(),
            port,
        }],
        key: vec![0x42; KEY_LEN],
        daemon_id: [0x24; DAEMON_ID_LEN],
        pid: std::process::id(),
        daemon_ver: "gh-shim-runtime-context-test".to_string(),
    };
    connection_file::write_atomic(&path, &connection).expect("write dead-daemon connection file");
    path
}

fn write_project_repo(root: &Path) -> PathBuf {
    write_project_repo_for(root, "project", "cortexkit/aft")
}

fn write_project_repo_for(root: &Path, name: &str, repository: &str) -> PathBuf {
    let project = root.join(name);
    fs::create_dir_all(&project).expect("create project directory");
    let initialized = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project)
        .status()
        .expect("initialize project repository");
    assert!(initialized.success(), "git init failed: {initialized}");
    let remote_added = Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            &format!("https://github.com/{repository}.git"),
        ])
        .current_dir(&project)
        .status()
        .expect("configure project origin");
    assert!(
        remote_added.success(),
        "git remote add failed: {remote_added}"
    );
    project
}

fn write_upstream_gh(bin: &Path) {
    let gh = bin.join("gh");
    fs::create_dir_all(bin).expect("create fake upstream bin directory");
    test_helpers::executable_cache::write_executable(
        &gh,
        b"#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GH_SHIM_TEST_RECORD\"\nprintf 'r2-passthrough\\n'\nexit 73\n",
    )
    .expect("write fake upstream gh");
}

fn write_upstream_gh_for_same_repo_rerun(bin: &Path, require_audit: bool) {
    fs::create_dir_all(bin).expect("create fake upstream bin directory");
    let (before_reads, write_result) = if require_audit {
        (
            "[ -s \"$GH_SHIM_TEST_AUDIT\" ] || exit 74\n",
            "printf 'audited-operator\\n'\n",
        )
    } else {
        ("", "printf 'r2-passthrough\\n'\n")
    };
    // The guard resolves the implicit repository, optionally resolves a job
    // to its run, and checks that the run's source repository matches.
    let script = [
        "#!/bin/sh\n",
        before_reads,
        r#"printf '%s\n' "$*" >> "$GH_SHIM_TEST_RECORD"
case "$*" in
  'repo view --json nameWithOwner,url')
    printf '%s\n' '{"nameWithOwner":"cortexkit/aft","url":"https://github.com/cortexkit/aft"}'
    exit 0 ;;
  'api repos/cortexkit/aft/actions/jobs/17 --hostname github.com')
    printf '%s\n' '{"id":17,"run_id":123}'
    exit 0 ;;
  'api repos/cortexkit/aft/actions/runs/123 --hostname github.com')
    printf '%s\n' '{"id":123,"head_repository":{"full_name":"cortexkit/aft"}}'
    exit 0 ;;
esac
"#,
        write_result,
        "exit 73\n",
    ]
    .concat();
    test_helpers::executable_cache::write_executable(&bin.join("gh"), script.as_bytes())
        .expect("write fake upstream gh with same-repository run metadata");
}

fn write_user_config(config_home: &Path, connection_file: &Path, enabled: Option<bool>) {
    write_config(
        config_home,
        json!({
            "subc": { "connection_file": connection_file },
            "github": { "shim": enabled.unwrap_or(true) },
        }),
    );
}

fn write_config(config_home: &Path, config: Value) {
    let config_dir = config_home.join("cortexkit");
    fs::create_dir_all(&config_dir).expect("create user config directory");
    fs::write(
        config_dir.join("aft.jsonc"),
        serde_json::to_vec_pretty(&config).expect("serialize user config"),
    )
    .expect("write user config");
}

fn unclassified_refusal(verb: &str, manifest_version: u64) -> String {
    format!(
        "gh-shim: gh_shim_unclassified: verb \"{verb}\" is not declared in manifest {manifest_version} (output flags such as --json/-q are not the reason); GH_SHIM_BYPASS does not apply to undeclared invocations - this verb needs a manifest declaration\n"
    )
}

/// Raw `gh api` refusals name the HTTP method and endpoint instead of the bare
/// verb, so an operator can see exactly which call needs a manifest entry.
fn unclassified_api_refusal(method: &str, endpoint: &str, manifest_version: u64) -> String {
    format!(
        "gh-shim: gh_shim_unclassified: api {method} /{endpoint} is not declared in manifest {manifest_version} (output flags such as --json/-q are not the reason); GH_SHIM_BYPASS does not apply to undeclared invocations - this verb needs a manifest declaration\n"
    )
}

fn admin_refusal(verb: &str) -> String {
    format!(
        "gh-shim: gh_shim_admin_tier: `{verb}` is administration-tier — it runs under the operator's identity, not the bot's. Re-run with GH_SHIM_BYPASS=operator; the shim records an operator-attributed audit line.\n"
    )
}

fn shim_status(
    project: &Path,
    config_home: &Path,
    state_home: &Path,
    home: &Path,
    upstream_bin: &Path,
    recorder: &Path,
) -> Value {
    let output = shim_command(
        &["--status"],
        project,
        config_home,
        state_home,
        home,
        upstream_bin,
        recorder,
    )
    .output()
    .expect("spawn gh shim status");
    assert!(
        output.status.success(),
        "status should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse gh shim status JSON")
}

fn snapshot_tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn collect(root: &Path, current: &Path, entries: &mut Vec<(PathBuf, Vec<u8>)>) {
        let Ok(directory) = fs::read_dir(current) else {
            return;
        };
        for entry in directory.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(root, &path, entries);
            } else if let Ok(bytes) = fs::read(&path) {
                entries.push((path.strip_prefix(root).unwrap().to_path_buf(), bytes));
            }
        }
    }

    let mut entries = Vec::new();
    collect(root, root, &mut entries);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

fn assert_status_provenance(report: &Value) {
    assert!(report["executing_image"]
        .as_str()
        .is_some_and(|image| !image.is_empty()));
    assert!(report["cached_manifest"]
        .get("verified_by_key_id")
        .is_some());
    assert_eq!(
        report["cached_manifest"]["pinned_trust_root_key_id"],
        "21fe31dfa154a261"
    );
}

const TEST_GH_SHIM_TICKET: &str = "00112233445566778899aabbccddeeff";

fn write_speech_start_view(root: &Path, state_home: &Path, version: u64) -> PathBuf {
    use sha2::Digest;

    let envelope =
        fs::read(state_home.join("cortexkit/aft/gh-shim/gh-routing-manifest.json")).unwrap();
    let ticket: Vec<u8> = (0..TEST_GH_SHIM_TICKET.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&TEST_GH_SHIM_TICKET[index..index + 2], 16).unwrap())
        .collect();
    let view = root.join("speech-start.json");
    fs::write(
        &view,
        serde_json::to_vec(&json!({
            "ticket_digest": blake3::derive_key("aft-gh-speech-ticket-v1", &ticket).to_vec(),
            "policy": {
                "artifact_id": "gh-routing-manifest",
                "version": version,
                "digest": sha2::Sha256::digest(&envelope).to_vec(),
                "signed_envelope": envelope,
            },
        }))
        .unwrap(),
    )
    .unwrap();
    view
}

fn shim_command(
    args: &[&str],
    project: &Path,
    config_home: &Path,
    state_home: &Path,
    home: &Path,
    upstream_bin: &Path,
    recorder: &Path,
) -> Command {
    let inherited_path = std::env::var_os("PATH").expect("test PATH");
    let path = std::env::join_paths(
        std::iter::once(upstream_bin.to_path_buf()).chain(std::env::split_paths(&inherited_path)),
    )
    .expect("build test PATH");
    let mut shim = Command::new(aft_binary());
    shim.arg("gh-shim")
        .args(args)
        .current_dir(project)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_STATE_HOME", state_home)
        .env("AFT_GH_SHIM_STATE_DIR", state_home.join("cortexkit/aft/gh-shim"))
        .env("AFT_GH_SHIM_TRUST_ANCHOR", crate::test_helpers::gh_fixture_anchor())
        .env("HOME", home)
        // Direct shim invocations bypass the shared AftProcess helper. Give each
        // fixture its own root so an unexpected future configure path cannot
        // write an index into the developer's shared storage.
        .env("AFT_STORAGE_DIR", state_home.join("aft-test-storage"))
        .env("PATH", path)
        .env("GH_SHIM_TEST_RECORD", recorder)
        // Stands in for the ticket the daemon gives an agent's command; the
        // fake daemons accept any ticket.
        .env("AFT_GH_SHIM_TICKET", TEST_GH_SHIM_TICKET)
        // Debug-build seam: keep the production 30 s relay budget out of the
        // silent-daemon tests, which pin a 5000 ms outcome-unknown message.
        .env("AFT_GH_SHIM_RELAY_TIMEOUT_MS", "5000")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_ENTERPRISE_TOKEN")
        .env_remove("GH_REPO")
        .env_remove("GH_SHIM_RENAME_PUBLISHED")
        .env_remove("GH_SHIM_BYPASS")
        // A test run from an AFT-governed shell inherits the daemon's enable
        // marker, which would override the config these fixtures write.
        .env_remove("AFT_GH_SHIM_ENABLED");
    shim
}

#[path = "gh_shim/rename_guard.rs"]
mod rename_guard;

#[path = "gh_shim/automatic.rs"]
mod automatic;
#[path = "gh_shim/deciding_states.rs"]
mod deciding_states;
#[path = "gh_shim/manifest_unavailable.rs"]
mod manifest_unavailable;

#[path = "gh_shim/environment_secret_stdin.rs"]
mod environment_secret_stdin;

#[path = "gh_shim/variable_stdin.rs"]
mod variable_stdin;

#[test]
fn gh_shim_governed_latch_refuses_bot_commands_across_restarts() {
    let temp = tempfile::tempdir().expect("create test root");
    let config = temp.path().join("config");
    let home = temp.path().join("home");
    let state = temp.path().join("state");
    let root = state.join("cortexkit/aft/gh-shim");
    let project = write_project_repo(temp.path());
    let upstream = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream);
    write_user_config(&config, &write_dead_connection_file(temp.path()), None);

    let run = |args: &[&str], ticket: bool| {
        let mut command =
            shim_command(args, &project, &config, &state, &home, &upstream, &recorder);
        if !ticket {
            command.env_remove("AFT_GH_SHIM_TICKET");
        }
        command.output().expect("spawn a new gh shim process")
    };
    let write = ["issue", "comment", "42", "--body", "test"];
    let read = ["issue", "view", "42"];
    assert_eq!(run(&write, true).status.code(), Some(73));
    assert_eq!(run(&read, true).status.code(), Some(73));

    write_fresh_manifest_from_fixture(
        &state,
        unix_seconds(),
        include_str!("fixtures/gh_shim/v20-manifest.json"),
        20,
    );
    assert_eq!(run(&["--version"], false).status.code(), Some(73));
    let marker = root.join("ever-governed");
    assert!(
        marker.is_file(),
        "accepting a signed manifest must latch governance"
    );
    let read_with_manifest = run(&read, true);
    assert_eq!(read_with_manifest.status.code(), Some(73));
    for entry in fs::read_dir(&root).unwrap().map(Result::unwrap) {
        if entry.path() != marker {
            if entry.file_type().unwrap().is_dir() {
                fs::remove_dir_all(entry.path()).unwrap();
            } else {
                fs::remove_file(entry.path()).unwrap();
            }
        }
    }
    fs::remove_file(&recorder).unwrap();

    let refused = run(&write, true);
    assert_eq!(refused.status.code(), Some(86));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("gh_shim_manifest_unavailable: GitHub writes are refused because this machine's signed routing manifest is missing or invalid"));
    let worker_read = shim_command(
        &read, &project, &config, &state, &home, &upstream, &recorder,
    )
    .env_remove("AFT_GH_SHIM_TICKET")
    .env("AFT_GH_SHIM_WORKER", "1")
    .output()
    .expect("spawn a worker read after restart");
    assert_eq!(worker_read.status.code(), Some(86));
    assert!(
        !recorder.exists(),
        "bot commands went through the operator's gh"
    );
    assert_eq!(run(&read, true).status.code(), Some(73));
    assert_eq!(run(&read, false).status.code(), Some(73));
}

#[test]
fn gh_shim_child_override_leaves_operator_state_canary_untouched() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let isolated_state = temp.path().join("isolated-state");
    let operator_xdg = temp.path().join("operator-xdg");
    let operator_home = temp.path().join("operator-home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_fresh_manifest(&isolated_state, unix_seconds());
    write_user_config(&config_home, &connection_file, None);
    let before = snapshot_tree(&operator_xdg);

    let output = shim_command(
        &["issue", "list"],
        &project,
        &config_home,
        &isolated_state,
        &operator_home,
        &upstream_bin,
        &recorder,
    )
    // Point HOME and XDG_STATE_HOME at canary directories. The child's
    // dedicated state-location override must take precedence so that records
    // written by the child leave both operator directories unchanged.
    .env("XDG_STATE_HOME", &operator_xdg)
    .env("HOME", &operator_home)
    .output()
    .expect("spawn canary gh shim child");

    assert_eq!(output.status.code(), Some(73));
    assert_eq!(snapshot_tree(&operator_xdg), before);
    assert!(snapshot_tree(&operator_home).is_empty());
}

#[test]
fn gh_shim_s2_one_agent_many_repos_exercises_binding_and_failure_arms() {
    const AGENT_ID: &str = "agent_d444250e2d503c07";
    const BOUND_REPOS: [&str; 3] = [
        "cortexkit/cortexkit-e2e",
        "cortexkit/cortexkit-account",
        "cortexkit/aft",
    ];

    let fixture: Value = serde_json::from_str(include_str!("fixtures/gh_shim/s2-manifest-v1.json"))
        .expect("parse S2 manifest fixture");
    let bindings = fixture["bindings"].as_object().expect("S2 bindings object");
    assert_eq!(bindings.len(), BOUND_REPOS.len());
    assert!(bindings.values().all(|agent| agent == AGENT_ID));

    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let home = temp.path().join("home");
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    write_upstream_gh(&upstream_bin);
    write_user_config(&config_home, &connection_file, None);

    // Each repository gets an independent state universe so a persisted binding
    // from one invocation cannot satisfy another repository's assertion.
    for (index, repository) in BOUND_REPOS.into_iter().enumerate() {
        let state_home = temp.path().join(format!("bound-state-{index}"));
        let project =
            write_project_repo_for(temp.path(), &format!("bound-project-{index}"), repository);
        let recorder = temp.path().join(format!("bound-recorder-{index}.txt"));
        write_fresh_s2_manifest(&state_home, unix_seconds());

        let output = shim_command(
            &["issue", "comment", "42", "--body", "S2 fixture"],
            &project,
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        )
        .output()
        .expect("spawn bound S2 governed invocation");
        assert_eq!(output.status.code(), Some(86));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "gh-shim: gh_shim_governance_unavailable: the governance daemon is unreachable and this repository's actions are identity-governed; retry after the daemon returns\n"
        );
        assert!(
            !recorder.exists(),
            "a bound governed invocation must never reach ambient gh"
        );

        let status = shim_status(
            &project,
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        );
        assert_eq!(status["agent_binding"]["repo"], repository);
        assert_eq!(status["agent_binding"]["agent_id"], AGENT_ID);
        assert_eq!(
            status["last_seam_refusal"]["code"],
            "gh_shim_governance_unavailable"
        );
        assert_eq!(status["cached_manifest"]["state"], "valid");
        assert_status_provenance(&status);
    }

    let unbound_state = temp.path().join("unbound-state");
    let unbound_project = write_project_repo_for(
        temp.path(),
        "unbound-project",
        "cortexkit/unmanifested-repository",
    );
    let unbound_recorder = temp.path().join("unbound-recorder.txt");
    write_fresh_s2_manifest(&unbound_state, unix_seconds());
    let unbound = shim_command(
        &["issue", "comment", "42", "--body", "S2 fixture"],
        &unbound_project,
        &config_home,
        &unbound_state,
        &home,
        &upstream_bin,
        &unbound_recorder,
    )
    .output()
    .expect("spawn unbound S2 governed invocation");
    // No bot is bound to this repository, so the comment cannot be bot speech;
    // it is refused rather than run under the operator's own gh login.
    assert_eq!(unbound.status.code(), Some(86));
    assert!(unbound.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&unbound.stderr),
        unbound_target_refusal(
            "`issue comment` targets cortexkit/unmanifested-repository, which is not a bot-bound repository (the signed gh routing manifest binds no bot to it)"
        )
    );
    assert!(
        !unbound_recorder.exists(),
        "an unbound write must not reach ambient gh"
    );
    let unbound_status = shim_status(
        &unbound_project,
        &config_home,
        &unbound_state,
        &home,
        &upstream_bin,
        &unbound_recorder,
    );
    assert!(unbound_status["agent_binding"].is_null());
    assert!(unbound_status["last_seam_refusal"].is_null());
    assert_eq!(unbound_status["cached_manifest"]["state"], "valid");
    assert_status_provenance(&unbound_status);

    let regressed_state = temp.path().join("regressed-state");
    let regressed_project =
        write_project_repo_for(temp.path(), "regressed-project", BOUND_REPOS[0]);
    let regressed_recorder = temp.path().join("regressed-recorder.txt");
    write_fresh_s2_manifest(&regressed_state, unix_seconds());
    let happy_status = shim_status(
        &regressed_project,
        &config_home,
        &regressed_state,
        &home,
        &upstream_bin,
        &regressed_recorder,
    );
    assert_eq!(happy_status["cached_manifest"]["state"], "valid");
    assert_status_provenance(&happy_status);

    let manifest_path = regressed_state.join("cortexkit/aft/gh-shim/gh-routing-manifest.json");
    let mut envelope: Value =
        serde_json::from_slice(&fs::read(&manifest_path).expect("read S2 manifest envelope"))
            .expect("parse S2 manifest envelope");
    envelope["key_id"] = json!("unknown-s2-test-key");
    fs::write(
        &manifest_path,
        serde_json::to_vec(&envelope).expect("serialize untrusted S2 envelope"),
    )
    .expect("write untrusted S2 envelope");

    let regressed = shim_command(
        &["issue", "comment", "42", "--body", "S2 fixture"],
        &regressed_project,
        &config_home,
        &regressed_state,
        &home,
        &upstream_bin,
        &regressed_recorder,
    )
    .output()
    .expect("spawn untrusted S2 governed invocation");
    assert_eq!(regressed.status.code(), Some(86));
    let regressed_stderr = String::from_utf8_lossy(&regressed.stderr);
    assert!(regressed_stderr.contains("gh_shim_manifest_regressed"));
    assert!(regressed_stderr.contains(
        "ask the operator to install a manifest signed by the daemon's pinned policy root"
    ));
    assert!(
        !regressed_recorder.exists(),
        "a regressed governed invocation must not reach ambient gh"
    );

    let regressed_status = shim_status(
        &regressed_project,
        &config_home,
        &regressed_state,
        &home,
        &upstream_bin,
        &regressed_recorder,
    );
    assert_eq!(regressed_status["cached_manifest"]["state"], "regressed");
    assert_ne!(
        regressed_status["cached_manifest"]["state"], happy_status["cached_manifest"]["state"],
        "the broken S2 fixture's status must disagree with its valid twin"
    );
    assert_eq!(
        regressed_status["cached_manifest"]["diagnostics"],
        json!([
            "gh_shim_status_manifest_regressed",
            "gh_shim_status_manifest_invalid"
        ])
    );
    assert_eq!(
        regressed_status["cached_manifest"]["diagnostic_guidance"],
        "ask the operator to install a manifest signed by the daemon's pinned policy root"
    );
    assert!(regressed_status["cached_manifest"]["verified_by_key_id"].is_null());
    assert_status_provenance(&regressed_status);
}

#[test]
fn gh_shim_daemon_probe_from_sync_entry_is_r2_without_a_runtime_panic() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_fresh_manifest(&state_home, unix_seconds());
    write_user_config(&config_home, &connection_file, None);

    let output = shim_command(
        &["issue", "list"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert_eq!(
        output.status.code(),
        Some(73),
        "R2 must delegate to the upstream gh stand-in; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "r2-passthrough\n",
        "the shim should pass the command through after determining R2"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("panicked at"),
        "the sync CLI probe must not require a pre-existing Tokio runtime: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        fs::read_to_string(&recorder).expect("read upstream invocation record"),
        "issue list\n"
    );

    let status = shim_command(
        &["--status"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim status");
    assert!(
        status.status.success(),
        "status should read the recorded rung: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let report: Value = serde_json::from_slice(&status.stdout).expect("parse gh shim status JSON");
    assert_eq!(report["last_rung"]["rung"], "R2");
    assert_eq!(
        report["last_rung"]["determination_inputs"]["daemon_unreachable"],
        "failed"
    );
    assert_eq!(
        report["last_rung"]["recorded_by_version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(report["last_rung"]["recorded_by_repo_key"], "cortexkit/aft");
    assert!(report["last_rung"]["recorded_by_image_path"]
        .as_str()
        .is_some_and(|path| !path.is_empty()));
    assert_eq!(
        report["cached_manifest"]["verified_by_key_id"],
        "21fe31dfa154a261"
    );
    assert_eq!(
        report["cached_manifest"]["pinned_trust_root_key_id"],
        "21fe31dfa154a261"
    );
}

#[test]
fn gh_shim_governed_manifest_passthroughs_no_verb_and_help_invocations() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_fresh_r3_cache(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    for args in [
        &[][..],
        &["--version"][..],
        &["--help"][..],
        &["-h"][..],
        &["help", "pr"][..],
    ] {
        let output = shim_command(
            args,
            &project,
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        )
        .output()
        .expect("spawn governed gh shim invocation");
        assert_eq!(
            output.status.code(),
            Some(73),
            "upstream passthrough: {args:?}"
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "r2-passthrough\n");
        assert!(
            output.stderr.is_empty(),
            "unexpected shim refusal: {args:?}"
        );
    }

    let undeclared_write = shim_command(
        &["release", "publish", "v1.0.0"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn undeclared governed gh shim invocation");
    assert_eq!(undeclared_write.status.code(), Some(86));
    assert!(undeclared_write.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&undeclared_write.stderr),
        unclassified_refusal("release publish", 1)
    );

    assert_eq!(
        fs::read_to_string(&recorder).expect("read upstream invocation record"),
        "\n--version\n--help\n-h\nhelp pr\n"
    );
}

#[test]
fn gh_shim_v9_admin_tuples_differ_from_raw_delete_and_keep_get_mechanical() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_v9_manifest(&state_home, now);
    write_fresh_r3_cache_for_repository(&state_home, now, 9, "cortexkit/insula");
    write_user_config(&config_home, &connection_file, None);

    // `run delete` is the admin verb this test compares against the raw API
    // delete below; the loop derives each verb's own text per iteration.
    let expected_admin_refusal = admin_refusal("run delete");
    for args in [
        &["repo", "edit", "cortexkit/insula", "--visibility", "public"][..],
        &[
            "repo",
            "edit",
            "cortexkit/insula",
            "--visibility",
            "private",
        ][..],
        &["run", "delete", "123", "--repo", "cortexkit/insula"][..],
    ] {
        let output = shim_command(
            args,
            &project,
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        )
        .output()
        .expect("spawn v9 admin gh shim invocation");
        assert_eq!(output.status.code(), Some(86));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            admin_refusal(&format!("{} {}", args[0], args[1]))
        );
    }

    let raw_api_delete = shim_command(
        &[
            "api",
            "-X",
            "DELETE",
            "repos/cortexkit/insula/actions/runs/123",
        ],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn raw API delete gh shim invocation");
    assert_eq!(raw_api_delete.status.code(), Some(86));
    assert!(raw_api_delete.stdout.is_empty());
    let raw_api_refusal = String::from_utf8_lossy(&raw_api_delete.stderr);
    assert_eq!(
        raw_api_refusal,
        unclassified_api_refusal("DELETE", "repos/cortexkit/insula/actions/runs/123", 9)
    );
    assert_ne!(
        expected_admin_refusal, raw_api_refusal,
        "native admin and raw API delete refusals must remain distinguishable"
    );

    let get_control = shim_command(
        &["api", "repos/cortexkit/insula", "--jq", ".name"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn mechanical GET gh shim invocation");
    assert_eq!(get_control.status.code(), Some(73));
    assert_eq!(
        String::from_utf8_lossy(&get_control.stdout),
        "r2-passthrough\n"
    );
    assert!(get_control.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(&recorder).expect("read mechanical GET invocation record"),
        "api repos/cortexkit/insula --jq .name\n"
    );
}

#[test]
fn gh_shim_operator_bypass_does_not_lift_unclassified_refusal_and_keeps_admin_message_unchanged() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_v9_manifest(&state_home, now);
    write_fresh_r3_cache_for_repository(&state_home, now, 9, "cortexkit/insula");
    write_user_config(&config_home, &connection_file, None);

    let unclassified = shim_command(
        &[
            "api",
            "-X",
            "DELETE",
            "repos/cortexkit/insula/actions/runs/123",
        ],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .env("GH_SHIM_BYPASS", "operator")
    .output()
    .expect("spawn operator-bypassed unclassified invocation");
    assert_eq!(unclassified.status.code(), Some(86));
    assert!(unclassified.stdout.is_empty());
    let unclassified_stderr = String::from_utf8_lossy(&unclassified.stderr);
    assert!(unclassified_stderr.contains(
        "GH_SHIM_BYPASS does not apply to undeclared invocations - this verb needs a manifest declaration"
    ));
    assert_eq!(
        unclassified_stderr,
        unclassified_api_refusal("DELETE", "repos/cortexkit/insula/actions/runs/123", 9)
    );

    let admin = shim_command(
        &["repo", "edit", "cortexkit/insula", "--visibility", "public"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn non-bypassed admin invocation");
    assert_eq!(admin.status.code(), Some(86));
    assert!(admin.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&admin.stderr),
        admin_refusal("repo edit")
    );
    assert!(!recorder.exists());
}

#[test]
fn gh_shim_v10_workflow_run_admin_tuple_differs_from_raw_dispatch_and_is_version_gated() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let home = temp.path().join("home");
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let v10_state = temp.path().join("v10-state");
    let v10_recorder = temp.path().join("v10-upstream-invocations.txt");
    let project = write_project_repo(temp.path());
    write_upstream_gh(&upstream_bin);
    write_user_config(&config_home, &connection_file, None);
    let now = unix_seconds();
    write_fresh_v10_manifest(&v10_state, now, 10);
    write_fresh_r3_cache_for_manifest(&v10_state, now, 10);

    let expected_admin_refusal = admin_refusal("workflow run");
    let workflow_run = ["workflow", "run", "ci.yml", "--ref", "main"];
    let admin = shim_command(
        &workflow_run,
        &project,
        &config_home,
        &v10_state,
        &home,
        &upstream_bin,
        &v10_recorder,
    )
    .output()
    .expect("spawn v10 admin workflow invocation");
    assert_eq!(admin.status.code(), Some(86));
    assert!(admin.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&admin.stderr),
        expected_admin_refusal
    );

    let operator = shim_command(
        &workflow_run,
        &project,
        &config_home,
        &v10_state,
        &home,
        &upstream_bin,
        &v10_recorder,
    )
    .env("GH_SHIM_BYPASS", "operator")
    .output()
    .expect("spawn operator-bypassed v10 workflow invocation");
    assert_eq!(operator.status.code(), Some(73));
    assert_eq!(
        String::from_utf8_lossy(&operator.stdout),
        "r2-passthrough\n"
    );
    assert!(operator.stderr.is_empty());

    let raw_api_dispatch = [
        "api",
        "-X",
        "POST",
        "repos/cortexkit/aft/actions/workflows/ci.yml/dispatches",
    ];
    let raw_v10 = shim_command(
        &raw_api_dispatch,
        &project,
        &config_home,
        &v10_state,
        &home,
        &upstream_bin,
        &v10_recorder,
    )
    .output()
    .expect("spawn raw v10 API dispatch invocation");
    assert_eq!(raw_v10.status.code(), Some(86));
    assert!(raw_v10.stdout.is_empty());
    let raw_v10_refusal = String::from_utf8_lossy(&raw_v10.stderr);
    assert_eq!(
        raw_v10_refusal,
        unclassified_api_refusal(
            "POST",
            "repos/cortexkit/aft/actions/workflows/ci.yml/dispatches",
            10
        )
    );
    assert_ne!(
        expected_admin_refusal, raw_v10_refusal,
        "native workflow admin and raw API dispatch refusals must remain distinguishable"
    );
    assert_eq!(
        fs::read_to_string(&v10_recorder).expect("read v10 upstream invocation record"),
        "workflow run ci.yml --ref main\n"
    );

    // Reuse the v10-style declaration contents with manifest version 9 to
    // verify that classification is controlled by the manifest version, not by
    // the declaration contents.
    let v9_state = temp.path().join("v9-shaped-state");
    let v9_recorder = temp.path().join("v9-shaped-upstream-invocations.txt");
    write_fresh_v10_manifest(&v9_state, now, 9);
    write_fresh_r3_cache_for_manifest(&v9_state, now, 9);

    let workflow_v9 = shim_command(
        &workflow_run,
        &project,
        &config_home,
        &v9_state,
        &home,
        &upstream_bin,
        &v9_recorder,
    )
    .output()
    .expect("spawn manifest 9 workflow invocation");
    assert_eq!(workflow_v9.status.code(), Some(86));
    assert!(workflow_v9.stdout.is_empty());
    let workflow_v9_refusal = String::from_utf8_lossy(&workflow_v9.stderr);
    assert_eq!(workflow_v9_refusal, unclassified_refusal("workflow run", 9));
    assert_ne!(expected_admin_refusal, workflow_v9_refusal);

    let raw_v9 = shim_command(
        &raw_api_dispatch,
        &project,
        &config_home,
        &v9_state,
        &home,
        &upstream_bin,
        &v9_recorder,
    )
    .output()
    .expect("spawn raw manifest 9 API dispatch invocation");
    assert_eq!(raw_v9.status.code(), Some(86));
    assert!(raw_v9.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&raw_v9.stderr),
        unclassified_api_refusal(
            "POST",
            "repos/cortexkit/aft/actions/workflows/ci.yml/dispatches",
            9
        )
    );
    assert!(!v9_recorder.exists());
}

#[test]
fn gh_shim_v10_comment_edit_last_is_governed_but_raw_comment_patch_is_unclassified() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_v10_manifest(&state_home, now, 10);
    write_fresh_r3_cache_for_manifest(&state_home, now, 10);
    write_user_config(&config_home, &connection_file, None);

    let governed_stderr = "gh-shim: gh_shim_governance_unavailable: the governance daemon is unreachable and this repository's actions are identity-governed; retry after the daemon returns\n";
    let bare_create = shim_command(
        &["issue", "comment", "42", "--body", "new comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn bare governed comment invocation");
    assert_eq!(bare_create.status.code(), Some(86));
    assert_eq!(
        String::from_utf8_lossy(&bare_create.stderr),
        governed_stderr
    );

    for args in [
        &[
            "issue",
            "comment",
            "42",
            "--body",
            "replace the draft",
            "--edit-last",
        ][..],
        &[
            "pr",
            "comment",
            "7",
            "--body",
            "replace the draft",
            "--edit-last",
        ][..],
    ] {
        let output = shim_command(
            args,
            &project,
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        )
        .output()
        .expect("spawn governed edit-last invocation");
        assert_eq!(
            output.status.code(),
            Some(86),
            "edit-last must stay governed"
        );
        assert_eq!(String::from_utf8_lossy(&output.stderr), governed_stderr);
        assert!(output.stdout.is_empty());
    }

    // Raw PATCH is deliberately outside the GET-only API seam: an issue-comment
    // id is repository-scoped and can identify a human contributor's comment.
    let raw_patch = shim_command(
        &[
            "api",
            "--method",
            "PATCH",
            "repos/cortexkit/aft/issues/comments/123",
        ],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn raw comment PATCH invocation");
    assert_eq!(raw_patch.status.code(), Some(86));
    let raw_patch_refusal = String::from_utf8_lossy(&raw_patch.stderr);
    assert_eq!(
        raw_patch_refusal,
        unclassified_api_refusal("PATCH", "repos/cortexkit/aft/issues/comments/123", 10)
    );
    assert_ne!(raw_patch_refusal, governed_stderr);
    assert!(raw_patch.stdout.is_empty());

    // --delete-last performs a different mutation and is not an alias for the
    // authenticated-user-only edit operation performed by --edit-last.
    let delete_last = shim_command(
        &[
            "pr",
            "comment",
            "7",
            "--body",
            "replace the draft",
            "--delete-last",
        ],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn unclassified delete-last invocation");
    assert_eq!(delete_last.status.code(), Some(86));
    assert_eq!(
        String::from_utf8_lossy(&delete_last.stderr),
        unclassified_refusal("pr comment", 10)
    );
    assert!(
        !recorder.exists(),
        "refused or governed writes must not reach gh"
    );
}

#[test]
fn gh_shim_provisioned_head_runs_local_text_but_worker_version_stays_refused() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_fresh_v10_manifest(&state_home, unix_seconds(), 10);
    write_user_config(&config_home, &connection_file, None);
    let view = write_speech_start_view(temp.path(), &state_home, 10);
    let shim = |args: &[&str], cwd: &Path| {
        shim_command(
            args,
            cwd,
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        )
    };

    // Outside the project checkout, the shim reaches its last check before running native gh.
    let worker = shim(&["version"], temp.path())
        .env_remove("AFT_GH_SPEECH_PROVISIONED")
        .env_remove("AFT_GH_SPEECH_START_VIEW")
        .env_remove("AFT_GH_SHIM_TICKET")
        .env("AFT_GH_SHIM_WORKER", "1")
        .env("AFT_GH_WORKER_WRITE_POLICY", "1")
        .output()
        .expect("spawn worker gh shim");
    assert_eq!(worker.status.code(), Some(86));
    assert!(worker.stdout.is_empty());
    assert_eq!(String::from_utf8_lossy(&worker.stderr), "gh-shim: gh_shim_worker_native_gh: operator gh is not available to worker-marked shells; use governed reads or bot speech\n");
    assert!(!recorder.exists());

    for args in [
        &["version"][..],
        &["--version"][..],
        &["help", "issue"][..],
        &["completion", "zsh"][..],
    ] {
        let output = shim(args, &project)
            .env("AFT_GH_SPEECH_PROVISIONED", "1")
            .env("AFT_GH_SPEECH_START_VIEW", &view)
            .env_remove("AFT_GH_SHIM_WORKER")
            .env_remove("AFT_GH_WORKER_WRITE_POLICY")
            .output()
            .expect("spawn provisioned head gh shim");
        assert_eq!(
            output.status.code(),
            Some(73),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"r2-passthrough\n");
        assert!(output.stderr.is_empty(), "{args:?}");
    }
    assert_eq!(
        fs::read_to_string(&recorder).unwrap(),
        "version\n--version\nhelp issue\ncompletion zsh\n"
    );
}

#[test]
fn gh_shim_provisioned_head_operator_admin_bypass_is_audited() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    let now = unix_seconds();
    write_fresh_v10_admin_manifest(&state_home, now);
    write_fresh_r3_cache_for_manifest(&state_home, now, 10);
    write_user_config(&config_home, &connection_file, None);

    let shim_state = state_home.join("cortexkit/aft/gh-shim");
    let view = write_speech_start_view(temp.path(), &state_home, 10);
    let audit_path = shim_state.join("operator-bypass.jsonl");
    write_upstream_gh_for_same_repo_rerun(&upstream_bin, true);
    let commands = [
        ("run rerun", vec!["run", "rerun", "123", "--failed"]),
        ("pr merge", vec!["pr", "merge", "7", "--squash"]),
    ];
    for bypass in [false, true] {
        for (tuple, args) in &commands {
            let mut command = shim_command(
                args,
                &project,
                &config_home,
                &state_home,
                &home,
                &upstream_bin,
                &recorder,
            );
            command
                .env("AFT_GH_SPEECH_PROVISIONED", "1")
                .env("AFT_GH_SPEECH_START_VIEW", &view)
                .env("GH_SHIM_TEST_AUDIT", &audit_path)
                .env_remove("AFT_GH_SHIM_WORKER")
                .env_remove("AFT_GH_WORKER_WRITE_POLICY");
            if bypass {
                command.env("GH_SHIM_BYPASS", "operator");
            }
            let output = command.output().expect("spawn provisioned head shim");
            if bypass {
                assert_eq!(
                    output.status.code(),
                    Some(73),
                    "{tuple}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(output.stdout, b"audited-operator\n");
                assert!(output.stderr.is_empty(), "{tuple}");
            } else {
                assert_eq!(output.status.code(), Some(86), "{tuple}");
                assert!(output.stdout.is_empty(), "{tuple}");
                let refusal = String::from_utf8_lossy(&output.stderr);
                assert_eq!(refusal, "gh-shim: gh_shim_seam_refusal: task_gh_policy_denied: this GitHub write is not allowed by the routing policy the command started under, or by the current one (not_governed); use a permitted operation, or ask the operator to update the policy and start the command again. This GitHub command is not a bot operation. If it should run as the operator, run it again with GH_SHIM_BYPASS=operator; the shim records that use.\n", "{tuple}");
                assert!(!recorder.exists());
                assert!(!audit_path.exists());
            }
        }
    }
    assert_eq!(
        fs::read_to_string(recorder).unwrap(),
        concat!(
            "repo view --json nameWithOwner,url\n",
            "api repos/cortexkit/aft/actions/runs/123 --hostname github.com\n",
            "run rerun --repo github.com/cortexkit/aft 123 --failed\n",
            "pr merge 7 --squash\n",
        )
    );
    let audit = fs::read_to_string(audit_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(audit.len(), 2);
    for (record, (tuple, _)) in audit.iter().zip(&commands) {
        assert_eq!(record["tuple"], *tuple);
        assert_eq!(record["repository"], "cortexkit/aft");
    }
}

#[test]
fn gh_shim_v10_run_rerun_is_operator_bypassed_reads_passthrough_and_cancel_is_refused() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh_for_same_repo_rerun(&upstream_bin, false);
    let now = unix_seconds();
    // The signed test manifest includes `run rerun` and `run cancel`, so this
    // test reaches the code-side review decision instead of failing earlier
    // because either action is absent from the manifest.
    write_fresh_v10_admin_manifest(&state_home, now);
    write_fresh_r3_cache_for_manifest(&state_home, now, 10);
    write_user_config(&config_home, &connection_file, None);

    let expected_admin_refusal = admin_refusal("run rerun");
    let rerun_without_bypass = shim_command(
        &["run", "rerun", "123", "--failed"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn non-bypassed rerun");
    assert_eq!(rerun_without_bypass.status.code(), Some(86));
    assert!(rerun_without_bypass.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&rerun_without_bypass.stderr),
        expected_admin_refusal
    );

    let rerun_with_bypass = shim_command(
        &["run", "rerun", "123", "--job", "17"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .env("GH_SHIM_BYPASS", "operator")
    .output()
    .expect("spawn operator-bypassed rerun");
    assert_eq!(
        rerun_with_bypass.status.code(),
        Some(73),
        "{}",
        String::from_utf8_lossy(&rerun_with_bypass.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&rerun_with_bypass.stdout),
        "r2-passthrough\n"
    );
    assert!(rerun_with_bypass.stderr.is_empty());

    let audit_path = state_home.join("cortexkit/aft/gh-shim/operator-bypass.jsonl");
    let audit_records = fs::read_to_string(audit_path)
        .expect("read rerun bypass audit")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("parse rerun bypass audit row"))
        .collect::<Vec<_>>();
    assert_eq!(audit_records.len(), 1);
    assert_eq!(audit_records[0]["tuple"], "run rerun");
    assert_eq!(audit_records[0]["repository"], "cortexkit/aft");

    for args in [&["run", "view", "123"][..], &["run", "watch", "123"][..]] {
        let read = shim_command(
            args,
            &project,
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        )
        .output()
        .expect("spawn mechanical Actions read");
        assert_eq!(read.status.code(), Some(73), "read passthrough: {args:?}");
        assert_eq!(String::from_utf8_lossy(&read.stdout), "r2-passthrough\n");
        assert!(read.stderr.is_empty());
    }

    let cancel = shim_command(
        &["run", "cancel", "123"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .env("GH_SHIM_BYPASS", "operator")
    .output()
    .expect("spawn operator-bypassed cancel");
    assert_eq!(cancel.status.code(), Some(86));
    assert!(cancel.stdout.is_empty());
    let cancel_refusal = String::from_utf8_lossy(&cancel.stderr);
    assert_eq!(cancel_refusal, unclassified_refusal("run cancel", 10));
    assert_ne!(
        expected_admin_refusal, cancel_refusal,
        "rerun's reviewed admin refusal and cancel's unclassified refusal must differ"
    );

    assert_eq!(
        fs::read_to_string(recorder).expect("read upstream invocation record"),
        concat!(
            "repo view --json nameWithOwner,url\n",
            "api repos/cortexkit/aft/actions/jobs/17 --hostname github.com\n",
            "api repos/cortexkit/aft/actions/runs/123 --hostname github.com\n",
            "run rerun --repo github.com/cortexkit/aft 123 --job 17\n",
            "run view 123\n",
            "run watch 123\n",
        )
    );
}

#[test]
fn gh_shim_v15_cancel_uses_named_admin_refusal_and_operator_bypass() {
    let temp = tempfile::tempdir().unwrap();
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest_from_fixture(
        &state_home,
        now,
        include_str!("fixtures/gh_shim/v15-manifest.json"),
        15,
    );
    write_fresh_r3_cache_for_manifest(&state_home, now, 15);
    write_user_config(&config_home, &connection_file, None);
    let args = ["run", "cancel", "123", "--force"];
    let refused = shim_command(
        &args,
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .unwrap();
    assert_eq!(refused.status.code(), Some(86));
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        admin_refusal("run cancel")
    );
    assert!(!recorder.exists());
    let admitted = shim_command(
        &args,
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .env("GH_SHIM_BYPASS", "operator")
    .output()
    .unwrap();
    assert_eq!(admitted.status.code(), Some(73), "{:?}", admitted);
    assert_eq!(
        fs::read_to_string(recorder).unwrap(),
        "run cancel 123 --force\n"
    );
    let audit =
        fs::read_to_string(state_home.join("cortexkit/aft/gh-shim/operator-bypass.jsonl")).unwrap();
    let rows: Vec<Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["tuple"], "run cancel");
    assert_eq!(rows[0]["repository"], "cortexkit/aft");
}

#[test]
fn gh_shim_bound_v13_release_view_delegates_to_upstream() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_v13_manifest(&state_home, now);
    write_fresh_r3_cache_for_manifest(&state_home, now, 13);
    write_user_config(&config_home, &connection_file, None);

    let release_view = shim_command(
        &["release", "view", "v0.56.2"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn mechanical release view");

    assert_eq!(release_view.status.code(), Some(73));
    assert_eq!(
        String::from_utf8_lossy(&release_view.stdout),
        "r2-passthrough\n"
    );
    assert!(release_view.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(recorder).expect("read upstream invocation record"),
        "release view v0.56.2\n"
    );
}

#[test]
fn gh_shim_governed_binding_refuses_writes_when_daemon_is_unreachable() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_fresh_manifest(&state_home, unix_seconds());
    write_user_config(&config_home, &connection_file, None);

    let expected_stderr = "gh-shim: gh_shim_governance_unavailable: the governance daemon is unreachable and this repository's actions are identity-governed; retry after the daemon returns\n";
    for args in [
        &["issue", "comment", "42", "--body", "hello"][..],
        &["pr", "merge", "42"][..],
    ] {
        let output = shim_command(
            args,
            &project,
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        )
        .output()
        .expect("spawn governed gh shim invocation");
        assert_eq!(output.status.code(), Some(86));
        assert!(output.stdout.is_empty());
        assert_eq!(String::from_utf8_lossy(&output.stderr), expected_stderr);
        assert!(
            !recorder.exists(),
            "governed and admin actions must not reach upstream gh"
        );
    }

    let unclassified = shim_command(
        &["alias", "set", "shortcut", "issue list"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn unclassified gh shim invocation");
    assert_eq!(unclassified.status.code(), Some(86));
    assert!(unclassified.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&unclassified.stderr),
        unclassified_refusal("alias set", 1)
    );
    assert!(
        !recorder.exists(),
        "unclassified actions on a governed repository must not reach upstream gh"
    );

    let status = shim_command(
        &["--status"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim status");
    assert!(status.status.success());
    let report: Value = serde_json::from_slice(&status.stdout).expect("parse gh shim status JSON");
    assert_eq!(
        report["last_seam_refusal"]["code"],
        "gh_shim_governance_unavailable"
    );

    let mechanical = shim_command(
        &["issue", "view", "42"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn mechanical gh shim invocation");
    assert_eq!(mechanical.status.code(), Some(73));
    assert_eq!(
        String::from_utf8_lossy(&mechanical.stdout),
        "r2-passthrough\n"
    );
    assert_eq!(
        fs::read_to_string(&recorder).expect("read upstream invocation record"),
        "issue view 42\n"
    );
}

#[test]
fn gh_shim_bound_write_refuses_at_r1_without_reason_string_allowlisting() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    write_config(&config_home, json!({"github":{"shim":true}}));
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_fresh_manifest(&state_home, unix_seconds());

    let output = shim_command(
        &["issue", "comment", "42", "--body", "hello"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn R1 governed gh shim invocation");
    assert_eq!(output.status.code(), Some(86));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "gh-shim: gh_shim_governance_unavailable: the governance daemon is unreachable and this repository's actions are identity-governed; retry after the daemon returns\n"
    );
    assert!(
        !recorder.exists(),
        "a bound governed write at R1 must not reach ambient gh credentials"
    );

    let admin = shim_command(
        &["pr", "merge", "42"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .env("GH_SHIM_BYPASS", "operator")
    .output()
    .expect("spawn R1 admin gh shim invocation");
    assert_eq!(admin.status.code(), Some(86));
    assert_eq!(
        String::from_utf8_lossy(&admin.stderr),
        "gh-shim: gh_shim_governance_unavailable: the governance daemon is unreachable and this repository's actions are identity-governed; retry after the daemon returns\n"
    );
    assert!(
        !recorder.exists(),
        "R1 must refuse admin actions before considering operator bypass"
    );
}

#[test]
fn gh_shim_bound_governed_write_refuses_ambient_credential_identity_ambiguity() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_fresh_ambient_credentials_r2_cache(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    let output = shim_command(
        &["issue", "comment", "42", "--body", "hello"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .env("GH_TOKEN", "ambient-operator-credential")
    .output()
    .expect("spawn identity-ambiguous governed gh shim invocation");
    assert_eq!(output.status.code(), Some(86));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "gh-shim: gh_shim_governance_unavailable: the governance daemon is unreachable and this repository's actions are identity-governed; retry after the daemon returns\n"
    );
    assert!(
        !recorder.exists(),
        "ambient credentials must not receive a bound governed invocation"
    );
}

#[test]
fn gh_shim_without_manifest_history_passes_write_when_daemon_is_unreachable() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_user_config(&config_home, &connection_file, None);

    let output = shim_command(
        &["issue", "comment", "42", "--body", "hello"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn dormant gh shim invocation");
    assert_eq!(output.status.code(), Some(73), "{output:?}");
    assert_eq!(output.stdout, b"r2-passthrough\n");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        fs::read(recorder).unwrap(),
        b"issue comment 42 --body hello\n"
    );
}

#[test]
fn gh_shim_invalid_manifest_announces_ambient_fallback_for_a_safe_read_only() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    write_config(&config_home, json!({"github":{"shim":true}}));
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_invalid_manifest(&state_home, unix_seconds());

    let refused = shim_command(
        &["issue", "comment", "42", "--body", "hello"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn invalid-manifest gh shim invocation");
    assert_eq!(refused.status.code(), Some(86));
    assert!(refused
        .stderr
        .starts_with(b"gh-shim: gh_shim_manifest_unavailable: "));
    assert!(!recorder.exists());

    let output = shim_command(
        &["issue", "view", "42"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn a safe read with an invalid manifest");
    assert_eq!(output.status.code(), Some(73));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "r2-passthrough\n");
    assert_eq!(
        output.stderr,
        b"gh-shim: manifest invalid (untrusted manifest key id gh-routing-untrusted-test-key); executing with ambient gh credentials\n"
    );
    assert_eq!(
        fs::read_to_string(&recorder).expect("read upstream invocation record"),
        "issue view 42\n"
    );
}

#[test]
fn gh_shim_disabled_by_config_overrides_governance_stickiness() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_fresh_manifest(&state_home, unix_seconds());
    write_user_config(&config_home, &connection_file, Some(false));

    let output = shim_command(
        &["issue", "comment", "42", "--body", "hello"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn disabled gh shim invocation");
    assert_eq!(output.status.code(), Some(73));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "r2-passthrough\n");
    assert!(output.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(&recorder).expect("read upstream invocation record"),
        "issue comment 42 --body hello\n"
    );
}

#[test]
fn gh_shim_v11_thread_state_verbs_stay_admin_and_v12_refuses_reason_and_delete_branch() {
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let home = temp.path().join("home");
    let connection_file = write_dead_connection_file(temp.path());
    let upstream_bin = temp.path().join("upstream-bin");
    let project = write_project_repo(temp.path());
    write_upstream_gh(&upstream_bin);
    write_user_config(&config_home, &connection_file, None);
    let now = unix_seconds();

    let v11_state = temp.path().join("v11-state");
    let v11_recorder = temp.path().join("v11-upstream-invocations.txt");
    write_fresh_v11_manifest(&v11_state, now);
    write_fresh_r3_cache_for_manifest(&v11_state, now, 11);
    for args in [
        &["issue", "close", "42"][..],
        &["issue", "reopen", "42"][..],
        &["pr", "close", "7"][..],
        &["pr", "reopen", "7"][..],
    ] {
        let output = shim_command(
            args,
            &project,
            &config_home,
            &v11_state,
            &home,
            &upstream_bin,
            &v11_recorder,
        )
        .output()
        .expect("spawn v11 admin thread-state invocation");
        assert_eq!(output.status.code(), Some(86));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            admin_refusal(&format!("{} {}", args[0], args[1]))
        );
    }
    assert!(
        !v11_recorder.exists(),
        "v11 admin thread-state verbs must not reach upstream gh"
    );

    let v12_state = temp.path().join("v12-state");
    let v12_recorder = temp.path().join("v12-upstream-invocations.txt");
    write_fresh_v12_manifest(&v12_state, now);
    write_fresh_r3_cache_for_manifest(&v12_state, now, 12);

    let missing_reason = shim_command(
        &["issue", "close", "42", "--repo", "cortexkit/aft"],
        &project,
        &config_home,
        &v12_state,
        &home,
        &upstream_bin,
        &v12_recorder,
    )
    .output()
    .expect("spawn v12 issue close without --reason");
    assert_eq!(missing_reason.status.code(), Some(86));
    assert!(missing_reason.stdout.is_empty());
    let missing_stderr = String::from_utf8_lossy(&missing_reason.stderr);
    assert!(
        missing_stderr.contains("gh_shim_missing_reason"),
        "missing --reason must use the typed refusal: {missing_stderr}"
    );
    assert!(
        missing_stderr.contains("--reason"),
        "missing-reason refusal must name --reason: {missing_stderr}"
    );

    for flag in ["--delete-branch", "-d"] {
        let output = shim_command(
            &["pr", "close", "7", flag, "--repo", "cortexkit/aft"],
            &project,
            &config_home,
            &v12_state,
            &home,
            &upstream_bin,
            &v12_recorder,
        )
        .output()
        .expect("spawn v12 pr close with destructive flag");
        assert_eq!(output.status.code(), Some(86));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("gh_shim_destructive_flag"),
            "{flag} must use gh_shim_destructive_flag: {stderr}"
        );
        assert!(
            stderr.contains(flag),
            "destructive refusal must name {flag}: {stderr}"
        );
        assert!(
            stderr.contains("branch deletion stays undeclared"),
            "destructive refusal must keep branch deletion undeclared: {stderr}"
        );
    }
    assert!(
        !v12_recorder.exists(),
        "v12 pre-routing refusals must not reach upstream gh"
    );
}

#[test]
fn shim_invoked_as_gh_skips_its_managed_path_entry_and_execs_upstream_once() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("create test root");
    let project = write_project_repo(temp.path());
    let shims = temp.path().join("shims");
    let upstream = temp.path().join("upstream");
    let recorder = temp.path().join("upstream-invocations.txt");
    fs::create_dir_all(&shims).expect("create shims directory");
    symlink(aft_binary(), shims.join("gh")).expect("create managed gh link");
    write_upstream_gh(&upstream);
    let inherited = std::env::var_os("PATH").expect("test PATH");
    let path = std::env::join_paths(
        [shims.clone(), upstream]
            .into_iter()
            .chain(std::env::split_paths(&inherited)),
    )
    .expect("build shim PATH");

    for args in [["issue", "list"], ["--help", "--status"]] {
        let output = Command::new(shims.join("gh"))
            .args(args)
            .current_dir(&project)
            .env("PATH", &path)
            .env("AFT_GH_SHIMS_DIR", &shims)
            .env(
                "AFT_GH_SHIM_STATE_DIR",
                temp.path().join("state/cortexkit/aft/gh-shim"),
            )
            .env("GH_SHIM_TEST_RECORD", &recorder)
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("XDG_STATE_HOME", temp.path().join("state"))
            .env("HOME", temp.path().join("home"))
            .output()
            .expect("spawn managed gh entry");

        assert_eq!(output.status.code(), Some(73), "{args:?}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "r2-passthrough\n");
        assert!(output.stderr.is_empty());
    }
    assert_eq!(
        fs::read_to_string(recorder).expect("read upstream invocation record"),
        "issue list\n--help --status\n"
    );
}

use std::time::Duration;
use subc_protocol::{Flags, Frame, FrameType, ModuleHelloAckBody, Priority, PROTOCOL_VERSION};

fn control_flags() -> Flags {
    Flags::new(false, Priority::Passive, false)
}

#[derive(Default)]
struct SlowDaemonConfig {
    handshake_delay: Duration,
    catalog_delay: Duration,
    open_route_delay: Duration,
    request_delay: Duration,
    /// When true, the configured stage delays apply only to the first
    /// accepted connection, so a retried probe (attempt 2) sees a fast
    /// daemon. Used to prove the discovery retry succeeds when the first
    /// attempt times out under load.
    first_connection_only: bool,
}

struct SlowTestDaemon {
    port: u16,
    key: Vec<u8>,
    daemon_id: [u8; DAEMON_ID_LEN],
    catalog_requests: Arc<AtomicUsize>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    server_task: Option<std::thread::JoinHandle<()>>,
}

impl SlowTestDaemon {
    fn spawn(config: SlowDaemonConfig) -> Self {
        Self::spawn_with_manifest_removal(config, None)
    }

    fn spawn_with_manifest_removal(config: SlowDaemonConfig, manifest: Option<PathBuf>) -> Self {
        Self::spawn_with_catalog(config, manifest, true)
    }

    fn spawn_with_catalog(
        config: SlowDaemonConfig,
        manifest: Option<PathBuf>,
        offer_write_relay: bool,
    ) -> Self {
        Self::spawn_with_removals(config, manifest, offer_write_relay, None)
    }

    fn spawn_removing_during_session_lookup(manifest: PathBuf) -> Self {
        Self::spawn_with_removals(SlowDaemonConfig::default(), None, true, Some(manifest))
    }

    fn spawn_with_removals(
        config: SlowDaemonConfig,
        manifest: Option<PathBuf>,
        offer_write_relay: bool,
        remove_during_session_lookup: Option<PathBuf>,
    ) -> Self {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test daemon");
        std_listener.set_nonblocking(true).expect("set nonblocking");
        let port = std_listener.local_addr().expect("local addr").port();
        let key = vec![0x42; KEY_LEN];
        let daemon_id = [0x24; DAEMON_ID_LEN];
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let key_clone = key.clone();
        let daemon_id_clone = daemon_id;
        let catalog_requests = Arc::new(AtomicUsize::new(0));
        let catalog_requests_clone = Arc::clone(&catalog_requests);

        let server_task = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .expect("build daemon tokio runtime");
            rt.block_on(async move {
                    let listener =
                        tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
                    let mut connection_count = 0usize;
                    loop {
                        tokio::select! {
                            _ = &mut shutdown_rx => break,
                            accepted = listener.accept() => {
                                let Ok((mut stream, _)) = accepted else { break; };
                                let k = key_clone.clone();
                                let d = daemon_id_clone;
                                let manifest = manifest.clone();
                                let remove_during_session_lookup = remove_during_session_lookup.clone();
                                let catalog_requests = Arc::clone(&catalog_requests_clone);
                                let first_connection = connection_count == 0;
                                connection_count += 1;
                                let hs_delay = if config.first_connection_only && !first_connection {
                                    Duration::ZERO
                                } else {
                                    config.handshake_delay
                                };
                                let cat_delay = if config.first_connection_only && !first_connection {
                                    Duration::ZERO
                                } else {
                                    config.catalog_delay
                                };
                                let open_delay = if config.first_connection_only && !first_connection {
                                    Duration::ZERO
                                } else {
                                    config.open_route_delay
                                };
                                let req_delay = if config.first_connection_only && !first_connection {
                                    Duration::ZERO
                                } else {
                                    config.request_delay
                                };
                                tokio::spawn(async move {
                                if hs_delay > Duration::ZERO {
                                    tokio::time::sleep(hs_delay).await;
                                }
                                if subc_transport::authenticate_server(
                                    &mut stream,
                                    &k,
                                    &d,
                                    FAKE_DAEMON_VERSION,
                                    Duration::from_secs(5),
                                )
                                .await
                                .is_err()
                                {
                                    return;
                                }

                                loop {
                                    let frame = match crate::subc_fake::read_frame(&mut stream).await {
                                        Ok(Some(frame)) => frame,
                                        _ => break,
                                    };

                                    match frame.header.ty {
                                        FrameType::Hello => {
                                            let ack = Frame::build(
                                                FrameType::HelloAck,
                                                control_flags(),
                                                0,
                                                0,
                                                frame.header.corr,
                                                serde_json::to_vec(&ModuleHelloAckBody {
                                                    negotiated_ver: PROTOCOL_VERSION,
                                                    subc_ops: Vec::new(),
                                                    subc_capabilities: Vec::new(),
                                                    storage: None,
                                                    machine_id: None,
                                                    resume_token: None,
                                                })
                                                .expect("hello ack body"),
                                            )
                                            .expect("hello ack frame");
                                            if subc_transport::write_frame(&mut stream, &ack).await.is_err() {
                                                break;
                                            }
                                        }
                                        FrameType::Request => {
                                            let op: Option<String> = serde_json::from_slice::<Value>(&frame.body)
                                                .ok()
                                                .and_then(|v| v.get("op").and_then(Value::as_str).map(String::from));

                                            if op.as_deref() == Some("catalog.list") {
                                                catalog_requests.fetch_add(1, Ordering::Relaxed);
                                                if let Some(path) = &manifest {
                                                    fs::remove_file(path).expect("remove manifest during discovery");
                                                }
                                                if !cat_delay.is_zero() {
                                                    tokio::time::sleep(cat_delay).await;
                                                }
                                                let mut operations = vec![json!({ "name": "gh_shim.bindings_read", "kind": "query" })];
                                                if offer_write_relay {
                                                    operations.push(json!({ "name": "gh_shim.bot_request", "kind": "mutate" }));
                                                }
                                                let response_body = json!({
                                                    "op": "catalog.list",
                                                    "generation": 1,
                                                    "modules": [{
                                                        "module_id": "aft",
                                                        "module_version": "0.1.0",
                                                        "roles": [{
                                                            "role": "management_surface",
                                                            "operations": operations,
                                                            "config_schema": {},
                                                            "observability": [],
                                                            "identity_scope": ["project"]
                                                        }],
                                                        "control_ops": []
                                                    }],
                                                    "subc_ops": ["catalog.list", "route.open"]
                                                });
                                                let resp = Frame::build_with_version(
                                                    frame.header.ver,
                                                    FrameType::Response,
                                                    frame.header.flags,
                                                    frame.header.channel,
                                                    frame.header.epoch,
                                                    frame.header.corr,
                                                    serde_json::to_vec(&response_body).expect("catalog json"),
                                                )
                                                .expect("catalog response frame");
                                                if subc_transport::write_frame(&mut stream, &resp).await.is_err() {
                                                    break;
                                                }
                                            } else if op.as_deref() == Some("route.open") {
                                                if !open_delay.is_zero() {
                                                    tokio::time::sleep(open_delay).await;
                                                }
                                                let response_body = json!({
                                                    "op": "route.open",
                                                    "route_channel": 42,
                                                    "route_epoch": 1
                                                });
                                                let resp = Frame::build_with_version(
                                                    frame.header.ver,
                                                    FrameType::Response,
                                                    frame.header.flags,
                                                    frame.header.channel,
                                                    frame.header.epoch,
                                                    frame.header.corr,
                                                    serde_json::to_vec(&response_body).expect("route open json"),
                                                )
                                                .expect("route open frame");
                                                if subc_transport::write_frame(&mut stream, &resp).await.is_err() {
                                                    break;
                                                }
                                            } else if op.as_deref() == Some("route.close") {
                                                let response_body = json!({ "op": "route.close" });
                                                let resp = Frame::build_with_version(
                                                    frame.header.ver,
                                                    FrameType::Response,
                                                    frame.header.flags,
                                                    frame.header.channel,
                                                    frame.header.epoch,
                                                    frame.header.corr,
                                                    serde_json::to_vec(&response_body).expect("route close json"),
                                                )
                                                .expect("route close frame");
                                                if subc_transport::write_frame(&mut stream, &resp).await.is_err() {
                                                    break;
                                                }
                                            } else if frame.header.channel == 42 {
                                                // The AFT daemon's gh shim relay: the version
                                                // check's bindings read, then the bot write.
                                                let response_body = if op.as_deref() == Some("gh_shim.session_context") {
                                                    if let Some(path) = &remove_during_session_lookup {
                                                        fs::remove_file(path).expect("remove manifest during the ticket lookup");
                                                    }
                                                    json!({"status":"ok","data":{"worker":false,"head":true}})
                                                } else if op.as_deref() == Some("gh_shim.bindings_read") {
                                                    json!({
                                                        "op": "gh_shim.bindings_read",
                                                        "status": "ok",
                                                        "data": {
                                                            "repo_binding_generation": 1,
                                                            "bindings": [{"repository": "cortexkit/aft", "app_handle_id": "h", "agent_id": "alfonso-aft"}]
                                                        }
                                                    })
                                                } else {
                                                    if !req_delay.is_zero() {
                                                        tokio::time::sleep(req_delay).await;
                                                    }
                                                    json!({
                                                        "op": "gh_shim.bot_request",
                                                        "status": "ok",
                                                        "data": {
                                                            "repo_binding_generation": 1,
                                                            "result": {
                                                                "status": "completed",
                                                                "result": { "url": "https://github.com/cortexkit/aft/issues/1#issuecomment-123", "id": 123 }
                                                            }
                                                        }
                                                    })
                                                };
                                                let resp = Frame::build_with_version(
                                                    frame.header.ver,
                                                    FrameType::Response,
                                                    frame.header.flags,
                                                    frame.header.channel,
                                                    frame.header.epoch,
                                                    frame.header.corr,
                                                    serde_json::to_vec(&response_body).expect("result json"),
                                                )
                                                .expect("result frame");
                                                if subc_transport::write_frame(&mut stream, &resp).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            });
                        }
                    }
                }
            });
        });

        Self {
            port,
            key,
            daemon_id,
            catalog_requests,
            shutdown_tx: Some(shutdown_tx),
            server_task: Some(server_task),
        }
    }

    fn write_connection_file(&self, path: &Path) {
        let conn = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".to_string(),
                port: self.port,
            }],
            key: self.key.clone(),
            daemon_id: self.daemon_id,
            pid: std::process::id(),
            daemon_ver: FAKE_DAEMON_VERSION.to_string(),
        };
        connection_file::write_atomic(path, &conn).expect("write test daemon connection file");
    }

    fn catalog_requests(&self) -> usize {
        self.catalog_requests.load(Ordering::Relaxed)
    }
}

impl Drop for SlowTestDaemon {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(task) = self.server_task.take() {
            let _ = task.join();
        }
    }
}

#[test]
fn gh_shim_slow_daemon_catalog_list_delay_routes_under_fallback_and_records_last_probe() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::ZERO,
        catalog_delay: Duration::from_secs(3),
        open_route_delay: Duration::ZERO,
        request_delay: Duration::ZERO,
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    // Write recently reachable R3 (30s ago, within 300s window)
    write_recently_reachable_r3_cache(&state_home, now, 30);

    // Run governed write: gh issue comment
    let output = shim_command(
        &["issue", "comment", "1", "--body", "test comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert!(
        output.status.success(),
        "slow daemon must route under fallback within 5s; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "https://github.com/cortexkit/aft/issues/1#issuecomment-123\n"
    );
    assert!(!recorder.exists(), "must not reach upstream gh");

    // Status inspection: last_probe shows catalog_list and timed_out
    let status = shim_status(
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    );
    assert_eq!(status["last_probe"]["stage"], "catalog_list");
    assert_eq!(status["last_probe"]["outcome"], "timed_out");
    assert!(status["last_probe"]["elapsed_ms"].as_u64().unwrap() >= 2000);
}

#[test]
fn gh_shim_slow_daemon_catalog_list_delay_expired_fallback_refuses_naming_stage() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::ZERO,
        catalog_delay: Duration::from_secs(6),
        open_route_delay: Duration::ZERO,
        request_delay: Duration::ZERO,
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    // Write expired R3 (301s ago, > 300s window)
    write_recently_reachable_r3_cache(&state_home, now, 301);

    let output = shim_command(
        &["issue", "comment", "1", "--body", "test comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert_eq!(output.status.code(), Some(86));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "gh-shim: gh_shim_governance_unavailable: governance probe timed out after 2000 ms at catalog_list (daemon may be busy; host load?) - this repository's actions are identity-governed, so the command was not run; retry\n"
    );

    let status = shim_status(
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    );
    assert_eq!(status["last_probe"]["stage"], "catalog_list");
    assert_eq!(status["last_probe"]["outcome"], "timed_out");
}

#[test]
fn gh_shim_slow_daemon_open_route_delay_expired_fallback_refuses_naming_stage() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::ZERO,
        catalog_delay: Duration::ZERO,
        open_route_delay: Duration::from_secs(6),
        request_delay: Duration::ZERO,
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    // Write expired R3 (301s ago, > 300s window)
    write_recently_reachable_r3_cache(&state_home, now, 301);

    let output = shim_command(
        &["issue", "comment", "1", "--body", "test comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert_eq!(output.status.code(), Some(86));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "gh-shim: gh_shim_governance_unavailable: governance probe timed out after 2000 ms at open_route (daemon may be busy; host load?) - this repository's actions are identity-governed, so the command was not run; retry\n"
    );

    let status = shim_status(
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    );
    assert_eq!(status["last_probe"]["stage"], "open_route");
    assert_eq!(status["last_probe"]["outcome"], "timed_out");
}

#[test]
fn gh_shim_slow_daemon_connect_delay_routes_under_fallback_and_records_last_probe() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::from_millis(2050),
        catalog_delay: Duration::ZERO,
        open_route_delay: Duration::ZERO,
        request_delay: Duration::ZERO,
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    // Write recently reachable R3 (30s ago, within 300s window)
    write_recently_reachable_r3_cache(&state_home, now, 30);

    let output = shim_command(
        &["issue", "comment", "1", "--body", "test comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert!(
        output.status.success(),
        "slow daemon at connect must route under fallback within 5s; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "https://github.com/cortexkit/aft/issues/1#issuecomment-123\n"
    );
    assert!(!recorder.exists(), "must not reach upstream gh");

    let status = shim_status(
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    );
    assert_eq!(status["last_probe"]["stage"], "connect");
    assert_eq!(status["last_probe"]["outcome"], "timed_out");
    assert!(status["last_probe"]["elapsed_ms"].as_u64().unwrap() >= 2000);
}

#[test]
fn gh_shim_slow_daemon_connect_delay_expired_fallback_refuses_with_unreachable_outcome() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::from_secs(6),
        catalog_delay: Duration::ZERO,
        open_route_delay: Duration::ZERO,
        request_delay: Duration::ZERO,
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    // Write expired R3 (301s ago, > 300s window)
    write_recently_reachable_r3_cache(&state_home, now, 301);

    let output = shim_command(
        &["issue", "comment", "1", "--body", "test comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert_eq!(output.status.code(), Some(86));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "gh-shim: gh_shim_governance_unavailable: the governance daemon is unreachable and this repository's actions are identity-governed; retry after the daemon returns\n"
    );

    let status = shim_status(
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    );
    assert_eq!(status["last_probe"]["stage"], "connect");
    assert_eq!(status["last_probe"]["outcome"], "timed_out");
    assert!(status["last_probe"]["elapsed_ms"].as_u64().unwrap() >= 2000);
}

#[test]
fn gh_shim_cached_unbound_repository_does_not_poison_bound_governed_write() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::ZERO,
        catalog_delay: Duration::ZERO,
        open_route_delay: Duration::ZERO,
        request_delay: Duration::ZERO,
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let bound = write_project_repo(temp.path());
    let unbound = write_project_repo_for(temp.path(), "unbound-project", "cortexkit/motor");
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    write_fresh_manifest(&state_home, unix_seconds());
    write_user_config(&config_home, &connection_file, None);
    let rung_path = state_home.join("cortexkit/aft/gh-shim/rung-cache.json");

    for explicit_target in [false, true] {
        let mut args = vec!["issue", "comment", "1", "--body", "bound bot comment"];
        if explicit_target {
            args.extend(["--repo", "cortexkit/aft"]);
        }
        // An unbound read can pass through without recording its governance
        // state if the 2 s discovery deadline expires on a loaded runner. The
        // cached_unbound_repository_does_not_poison_bound_governed_write unit
        // test in aft-github covers persisting R2 for a missing binding. Seed
        // that record here so each bound write starts with a fresh cache entry
        // from the other repository.
        fs::write(
            &rung_path,
            serde_json::to_vec(&json!({
                "rung": "R2",
                "as_of_unix_secs": unix_seconds(),
                "inputs": {
                    "connection_file": "ready",
                    "agent_binding_unavailable": "failed"
                },
                "manifest_version": 1,
                "recorded_by_repo_key": "cortexkit/motor"
            }))
            .expect("serialize unbound R2 rung cache"),
        )
        .expect("seed unbound R2 rung cache");
        let output = shim_command(
            &args,
            if explicit_target { &unbound } else { &bound },
            &config_home,
            &state_home,
            &home,
            &upstream_bin,
            &recorder,
        )
        .output()
        .expect("spawn bound governed write");
        assert!(
            output.status.success(),
            "bound write must rediscover and route with explicit_target={explicit_target}; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "https://github.com/cortexkit/aft/issues/1#issuecomment-123\n"
        );
        assert!(
            !recorder.exists(),
            "governed write must not use upstream gh"
        );
        let cached: Value = serde_json::from_slice(&fs::read(&rung_path).unwrap()).unwrap();
        assert_eq!(cached["rung"], "R3");
        assert_eq!(cached["recorded_by_repo_key"], "cortexkit/aft");
    }
}

#[test]
fn gh_shim_discovery_retry_succeeds_when_only_the_first_attempt_times_out() {
    // The daemon delays only the first accepted connection, so the first probe
    // attempt times out at the catalog_list stage and the single retry (after
    // the 250 ms backoff) sees a fast daemon and reaches R3.
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::ZERO,
        catalog_delay: Duration::from_secs(6),
        open_route_delay: Duration::ZERO,
        request_delay: Duration::ZERO,
        first_connection_only: true,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    // No cached R3: the probe must run and the retry must reach R3.
    let output = shim_command(
        &["issue", "comment", "1", "--body", "test comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert!(
        output.status.success(),
        "retry must route under fallback; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "https://github.com/cortexkit/aft/issues/1#issuecomment-123\n"
    );
    assert!(!recorder.exists(), "must not reach upstream gh");

    // The retry succeeded, so the last probe records the successful attempt.
    let status = shim_status(
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    );
    assert_eq!(status["last_probe"]["outcome"], "ready");
}

#[test]
fn gh_shim_slow_daemon_request_delay_reports_outcome_unknown_exit_87_and_records_seam_state() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::ZERO,
        catalog_delay: Duration::ZERO,
        open_route_delay: Duration::ZERO,
        request_delay: Duration::from_secs(6),
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    // Write recently reachable R3 (30s ago, within 300s window) so discovery is skipped
    // and route_governed is reached immediately.
    write_recently_reachable_r3_cache(&state_home, now, 30);

    let output = shim_command(
        &["issue", "comment", "1", "--body", "test comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert_eq!(output.status.code(), Some(87));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("gh_shim_outcome_unknown"),
        "stderr must name gh_shim_outcome_unknown: {stderr}"
    );
    assert!(
        stderr.contains("the governed request was sent but no reply arrived within 5000 ms — it may have executed; check before retrying"),
        "stderr must explain request was sent and outcome is unknown: {stderr}"
    );
    assert!(
        stderr
            .contains("for comments: gh api repos/<owner>/<repo>/issues/<n>/comments --jq '.[-1]'"),
        "stderr must include guidance for checking comment outcome: {stderr}"
    );
    assert!(!recorder.exists(), "must not reach upstream gh");

    // --status renders the new code in last_seam_refusal and last_probe
    let status = shim_status(
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    );
    assert_eq!(
        status["last_seam_refusal"]["code"],
        "gh_shim_outcome_unknown"
    );
    assert_eq!(status["last_probe"]["stage"], "request");
    assert_eq!(status["last_probe"]["outcome"], "timed_out");
    assert_eq!(status["last_probe"]["elapsed_ms"], 5000);
}

#[test]
fn gh_shim_governed_write_without_an_agent_session_ticket_refuses_before_the_daemon() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::ZERO,
        catalog_delay: Duration::ZERO,
        open_route_delay: Duration::ZERO,
        request_delay: Duration::ZERO,
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);
    write_recently_reachable_r3_cache(&state_home, now, 30);

    // A hand-opened terminal typing the head agent's session id is still not
    // an agent session: only the daemon-issued ticket carries one.
    let output = shim_command(
        &["issue", "comment", "1", "--body", "AFT_SESSION_ID=ses-head"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .env_remove("AFT_GH_SHIM_TICKET")
    .env("AFT_SESSION_ID", "ses-head")
    .output()
    .expect("spawn gh shim");

    assert_eq!(output.status.code(), Some(86));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "gh-shim: gh_shim_unbound_identity: no agent session is attached to this command; bot speech must come from an agent's own session\n"
    );
    assert!(output.stdout.is_empty());
    assert!(!recorder.exists(), "must not reach upstream gh");
}

#[test]
fn gh_shim_slow_daemon_open_route_delay_during_governed_call_refuses_as_not_run_exit_86() {
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        handshake_delay: Duration::ZERO,
        catalog_delay: Duration::ZERO,
        open_route_delay: Duration::from_secs(6),
        request_delay: Duration::ZERO,
        first_connection_only: false,
    });
    let temp = tempfile::tempdir().expect("create test root");
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let project = write_project_repo(temp.path());
    let connection_file = temp.path().join("subc-connection.json");
    daemon.write_connection_file(&connection_file);
    let upstream_bin = temp.path().join("upstream-bin");
    let recorder = temp.path().join("upstream-invocations.txt");
    write_upstream_gh(&upstream_bin);
    let now = unix_seconds();
    write_fresh_manifest(&state_home, now);
    write_user_config(&config_home, &connection_file, None);

    // Recently reachable R3 skips discovery and enters route_governed,
    // where open_route times out after 5000 ms before the request is written.
    write_recently_reachable_r3_cache(&state_home, now, 30);

    let output = shim_command(
        &["issue", "comment", "1", "--body", "test comment"],
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    )
    .output()
    .expect("spawn gh shim");

    assert_eq!(output.status.code(), Some(86));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("gh-shim: gh_shim_governance_unavailable: governance probe timed out after 5000 ms at open_route (daemon may be busy; host load?) - this repository's actions are identity-governed, so the command was not run; retry"),
        "stderr must retain not-run message and exit 86: {stderr}"
    );
    assert!(!recorder.exists(), "must not reach upstream gh");

    // --status reflects open_route timeout and governance_unavailable
    let status = shim_status(
        &project,
        &config_home,
        &state_home,
        &home,
        &upstream_bin,
        &recorder,
    );
    assert_eq!(
        status["last_seam_refusal"]["code"],
        "gh_shim_governance_unavailable"
    );
    assert_eq!(status["last_probe"]["stage"], "open_route");
    assert_eq!(status["last_probe"]["outcome"], "timed_out");
    assert_eq!(status["last_probe"]["elapsed_ms"], 5000);
}

/// Everything one unbound-target scenario needs: a signed v12 manifest that
/// binds only `cortexkit/aft`, an unreachable governance daemon, a stub
/// upstream `gh` that records each run, and a working directory.
struct UnboundTargetFixture {
    _temp: tempfile::TempDir,
    config_home: PathBuf,
    state_home: PathBuf,
    home: PathBuf,
    upstream_bin: PathBuf,
    recorder: PathBuf,
    /// A directory outside any git repository.
    outside: PathBuf,
    /// A checkout whose origin is the bound `cortexkit/aft`.
    bound_project: PathBuf,
}

impl UnboundTargetFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create test root");
        let config_home = temp.path().join("config");
        let state_home = temp.path().join("state");
        let home = temp.path().join("home");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).expect("create a directory outside any repository");
        let bound_project = write_project_repo(temp.path());
        let connection_file = write_dead_connection_file(temp.path());
        let upstream_bin = temp.path().join("upstream-bin");
        let recorder = temp.path().join("upstream-invocations.txt");
        write_upstream_gh(&upstream_bin);
        write_fresh_v12_manifest(&state_home, unix_seconds());
        write_user_config(&config_home, &connection_file, None);
        Self {
            _temp: temp,
            config_home,
            state_home,
            home,
            upstream_bin,
            recorder,
            outside,
            bound_project,
        }
    }

    fn run(&self, args: &[&str], cwd: &Path, bypass: bool) -> std::process::Output {
        let mut command = shim_command(
            args,
            cwd,
            &self.config_home,
            &self.state_home,
            &self.home,
            &self.upstream_bin,
            &self.recorder,
        );
        command.env_remove("GH_REPO");
        if bypass {
            command.env("GH_SHIM_BYPASS", "operator");
        }
        command.output().expect("spawn gh shim")
    }

    fn upstream_runs(&self) -> Option<String> {
        fs::read_to_string(&self.recorder).ok()
    }

    fn audit_records(&self) -> Vec<Value> {
        let path = self
            .state_home
            .join("cortexkit/aft/gh-shim/operator-bypass.jsonl");
        fs::read_to_string(path)
            .map(|text| {
                text.lines()
                    .map(|line| serde_json::from_str(line).expect("parse audit line"))
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn unbound_target_refusal(subject: &str) -> String {
    format!(
        "gh-shim: gh_shim_unbound_target: {subject}; bot speech is not possible there, and upstream gh would run it under the operator's own login. The operator can approve it: re-run with GH_SHIM_BYPASS=operator, and the shim records an operator-attributed audit line.\n"
    )
}

fn without_audit_origin(mut record: Value, cwd: &Path) -> Value {
    let fields = record.as_object_mut().expect("audit line is an object");
    let cwd = cwd.canonicalize().expect("canonicalize the fixture folder");
    assert_eq!(fields.remove("cwd"), Some(json!(cwd.to_string_lossy())));
    assert_eq!(fields.remove("parent_pid"), Some(json!(std::process::id())));
    if let Some(name) = fields.remove("parent_exe") {
        assert!(name.as_str().is_some_and(|name| !name.is_empty()));
    }
    record
}

fn audit_action(record: Value, cwd: &Path) -> Value {
    let mut record = without_audit_origin(record, cwd);
    let time = record.as_object_mut().unwrap().remove("as_of_unix_secs");
    assert!(
        time.is_some_and(|time| time.is_u64()),
        "audit line has a time"
    );
    record
}

#[test]
fn gh_shim_repo_create_outside_any_repository_is_refused_and_runs_audited_under_the_bypass() {
    let fixture = UnboundTargetFixture::new();
    let args = ["repo", "create", "cortexkit/common-auth", "--private"];

    let refused = fixture.run(&args, &fixture.outside, false);
    assert_eq!(refused.status.code(), Some(86));
    assert!(refused.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        unbound_target_refusal(
            "`repo create` creates the new repository cortexkit/common-auth, which is not a bot-bound repository (no manifest binding can cover it)"
        )
    );
    assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");
    assert!(fixture.audit_records().is_empty());

    let approved = fixture.run(&args, &fixture.outside, true);
    assert_eq!(approved.status.code(), Some(73));
    assert!(approved.stderr.is_empty());
    assert_eq!(
        fixture.upstream_runs().as_deref(),
        Some("repo create cortexkit/common-auth --private\n")
    );
    let records = fixture.audit_records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        audit_action(records[0].clone(), &fixture.outside),
        json!({ "tuple": "repo create", "repository": "cortexkit/common-auth" })
    );
}

#[test]
fn gh_shim_comment_on_an_unbound_external_repository_is_refused_and_runs_audited_under_the_bypass()
{
    let fixture = UnboundTargetFixture::new();
    // Run from inside the bound checkout: the comment still speaks in the
    // repository it names, which no bot is bound to.
    let args = [
        "issue",
        "comment",
        "12",
        "--repo",
        "earendil-works/pi",
        "--body",
        "hello",
    ];

    let refused = fixture.run(&args, &fixture.bound_project, false);
    assert_eq!(refused.status.code(), Some(86));
    assert!(refused.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        unbound_target_refusal(
            "`issue comment` targets earendil-works/pi, which is not a bot-bound repository (the signed gh routing manifest binds no bot to it)"
        )
    );
    assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");
    assert!(fixture.audit_records().is_empty());

    let approved = fixture.run(&args, &fixture.bound_project, true);
    assert_eq!(approved.status.code(), Some(73));
    assert!(approved.stderr.is_empty());
    assert_eq!(
        fixture.upstream_runs().as_deref(),
        Some("issue comment 12 --repo earendil-works/pi --body hello\n")
    );
    let records = fixture.audit_records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        audit_action(records[0].clone(), &fixture.bound_project),
        json!({ "tuple": "issue comment", "repository": "earendil-works/pi" })
    );
}

#[test]
fn gh_shim_reads_on_an_unbound_repository_pass_through() {
    let fixture = UnboundTargetFixture::new();
    for args in [
        &["issue", "view", "12", "--repo", "earendil-works/pi"][..],
        &["api", "repos/earendil-works/pi/issues"],
        &["run", "view", "7", "--log", "--repo", "earendil-works/pi"],
    ] {
        let output = fixture.run(args, &fixture.outside, false);
        assert_eq!(output.status.code(), Some(73), "{args:?} should delegate");
        assert!(
            output.stderr.is_empty(),
            "{args:?} should delegate silently"
        );
    }
    assert_eq!(
        fixture.upstream_runs().as_deref(),
        Some(
            "issue view 12 --repo earendil-works/pi\napi repos/earendil-works/pi/issues\nrun view 7 --log --repo earendil-works/pi\n"
        )
    );
    assert!(fixture.audit_records().is_empty());
}

#[test]
fn gh_shim_write_on_a_bound_repository_keeps_the_governed_path_with_or_without_the_bypass() {
    let fixture = UnboundTargetFixture::new();
    let args = ["issue", "comment", "42", "--body", "hello"];
    for bypass in [false, true] {
        let output = fixture.run(&args, &fixture.bound_project, bypass);
        assert_eq!(output.status.code(), Some(86));
        // The governance daemon is down, so the governed route refuses; it
        // never falls back to upstream gh, and the bypass does not reroute it.
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "gh-shim: gh_shim_governance_unavailable: the governance daemon is unreachable and this repository's actions are identity-governed; retry after the daemon returns\n"
        );
    }
    assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");
    assert!(fixture.audit_records().is_empty());
}

#[test]
fn gh_shim_write_with_an_undeterminable_target_is_refused() {
    let fixture = UnboundTargetFixture::new();
    let output = fixture.run(
        &["issue", "comment", "12", "--body", "hello"],
        &fixture.outside,
        false,
    );
    assert_eq!(output.status.code(), Some(86));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        unbound_target_refusal(
            "`issue comment` has no determinable target repository (no --repo, repository URL or GH_REPO names one, and the working directory has no github.com origin remote), so it cannot be shown to be a bot-bound repository"
        )
    );
    assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");
    assert!(fixture.audit_records().is_empty());
}

#[test]
fn gh_shim_unclassified_built_in_write_on_unbound_target_can_run_audited() {
    let cases: [(&[&str], &str, Option<&str>); 2] = [
        (
            &["codespace", "create", "--repo", "earendil-works/pi"],
            "`codespace create` targets earendil-works/pi, which is not a bot-bound repository (the signed gh routing manifest binds no bot to it)",
            Some("earendil-works/pi"),
        ),
        (
            &["codespace", "create"],
            "`codespace create` has no determinable target repository (no --repo, repository URL or GH_REPO names one, and the working directory has no github.com origin remote), so it cannot be shown to be a bot-bound repository",
            None,
        ),
    ];
    for (args, subject, repository) in cases {
        let fixture = UnboundTargetFixture::new();
        let refused = fixture.run(args, &fixture.outside, false);
        assert_eq!(refused.status.code(), Some(86), "{args:?}");
        assert!(refused.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&refused.stderr),
            unbound_target_refusal(subject)
        );
        assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");
        assert!(fixture.audit_records().is_empty());

        let approved = fixture.run(args, &fixture.outside, true);
        assert_eq!(approved.status.code(), Some(73), "{args:?}");
        assert!(approved.stderr.is_empty());
        assert_eq!(
            fixture.upstream_runs().as_deref(),
            Some(format!("{}\n", args.join(" ")).as_str())
        );
        let records = fixture.audit_records();
        assert_eq!(records.len(), 1);
        assert_eq!(
            audit_action(records[0].clone(), &fixture.outside),
            json!({"tuple":"codespace create","repository":repository})
        );
    }
}

#[test]
fn gh_shim_unrecognized_verbs_and_extension_exec_do_not_run_under_bypass() {
    let fixture = UnboundTargetFixture::new();
    for args in [
        &["agent-task", "create", "fix the build"][..],
        &["extension", "exec", "gh-ext", "--repo", "earendil-works/pi"][..],
        &["co", "7", "--repo", "earendil-works/pi"],
    ] {
        for bypass in [false, true] {
            let refused = fixture.run(args, &fixture.outside, bypass);
            assert_eq!(refused.status.code(), Some(86), "{args:?}");
            assert_eq!(String::from_utf8_lossy(&refused.stderr), "gh-shim: gh_shim_unclassified: the shim only runs recognized built-in gh commands; aliases and extensions are not allowed\n");
        }
    }
    assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");
    assert!(fixture.audit_records().is_empty());
}

#[test]
fn gh_shim_safe_list_groups_pass_through_on_an_unbound_target() {
    let fixture = UnboundTargetFixture::new();
    let groups: [&[&str]; 14] = [
        // Reads.
        &["issue", "view", "12", "--repo", "earendil-works/pi"],
        &["run", "download", "7", "--repo", "earendil-works/pi"],
        &["search", "issues", "flaky", "--repo", "earendil-works/pi"],
        &["status"],
        // Local machine only. (`auth status` is answered by the shim itself
        // once a manifest is installed; see the auth status test below.)
        &["config", "get", "editor"],
        &["config", "set", "editor", "vim"],
        &["alias", "list"],
        &["completion", "-s", "zsh"],
        &["extension", "list"],
        &["help", "repo"],
        &["version"],
        // Local copies and printing a URL.
        &["repo", "clone", "earendil-works/pi"],
        &["pr", "checkout", "7", "--repo", "earendil-works/pi"],
        &[
            "browse",
            "12",
            "--no-browser",
            "--repo",
            "earendil-works/pi",
        ],
    ];
    let mut expected = String::new();
    for args in groups {
        let output = fixture.run(args, &fixture.outside, false);
        assert_eq!(output.status.code(), Some(73), "{args:?} should delegate");
        assert!(
            output.stderr.is_empty(),
            "{args:?} should delegate silently"
        );
        expected.push_str(&args.join(" "));
        expected.push('\n');
    }
    assert_eq!(fixture.upstream_runs(), Some(expected));
    assert!(fixture.audit_records().is_empty());
}

#[test]
fn gh_shim_auth_status_answers_locally_with_the_governed_identity() {
    let fixture = UnboundTargetFixture::new();
    write_recently_reachable_r3_cache(&fixture.state_home, unix_seconds(), 30);
    let rung_path = fixture
        .state_home
        .join("cortexkit/aft/gh-shim/rung-cache.json");
    let rung_before = fs::read(&rung_path).expect("read rung cache");

    // In the bound checkout the bot the manifest names is the write identity.
    let bound = fixture.run(&["auth", "status"], &fixture.bound_project, false);
    let stdout = String::from_utf8_lossy(&bound.stdout);
    assert_eq!(bound.status.code(), Some(0), "{stdout}");
    assert!(bound.stderr.is_empty());
    assert!(stdout.contains("  Repository: cortexkit/aft\n"), "{stdout}");
    assert!(
        stdout.contains(
            "Governed writes: as alfonso-aft (the signed routing manifest binds cortexkit/aft to it)"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("  - Governed routing: ready (last rung R3"),
        "{stdout}"
    );

    // Outside any repository there is no binding, and the exit status says so.
    let outside = fixture.run(
        &["auth", "status", "-h", "github.com"],
        &fixture.outside,
        false,
    );
    let stderr = String::from_utf8_lossy(&outside.stderr);
    assert_eq!(outside.status.code(), Some(1), "{stderr}");
    assert!(outside.stdout.is_empty());
    assert!(
        stderr.contains("\nGoverned writes unavailable: no repository: "),
        "{stderr}"
    );

    // Neither answer ran upstream gh or probed the governance daemon.
    assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");
    assert_eq!(fs::read(&rung_path).expect("read rung cache"), rung_before);
    assert!(!fixture
        .state_home
        .join("cortexkit/aft/gh-shim/last-probe.json")
        .exists());
}

fn operator_credentials_refusal(command: &str, effect: &str) -> String {
    format!(
        "gh-shim: gh_shim_operator_credentials: `{command}` {effect}. The operator can approve it: re-run with GH_SHIM_BYPASS=operator, and the shim records an operator-attributed audit line.\n"
    )
}

const REVEALS_TOKEN: &str = "prints the operator's GitHub token into this agent's session, and with it an agent could call the GitHub API directly, around the shim";

#[test]
fn gh_shim_auth_token_is_refused_in_bound_and_unbound_places_and_runs_audited_under_the_bypass() {
    let fixture = UnboundTargetFixture::new();
    for cwd in [&fixture.outside, &fixture.bound_project] {
        let refused = fixture.run(&["auth", "token"], cwd, false);
        assert_eq!(refused.status.code(), Some(86), "from {cwd:?}");
        assert!(refused.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&refused.stderr),
            operator_credentials_refusal("auth token", REVEALS_TOKEN)
        );
    }
    for args in [
        &["auth", "status", "--show-token"][..],
        &["auth", "status", "-t"],
    ] {
        let refused = fixture.run(args, &fixture.outside, false);
        assert_eq!(refused.status.code(), Some(86), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&refused.stderr),
            operator_credentials_refusal("auth status", REVEALS_TOKEN)
        );
    }
    for subcommand in ["login", "logout", "refresh", "switch", "setup-git"] {
        for bypass in [false, true] {
            let refused = fixture.run(&["auth", subcommand], &fixture.bound_project, bypass);
            assert_eq!(
                refused.status.code(),
                Some(86),
                "auth {subcommand}, bypass={bypass}"
            );
            assert_eq!(
                String::from_utf8_lossy(&refused.stderr),
                "gh-shim: gh_shim_operator_credentials: gh configuration changes are not available through the shim with the operator bypass; ask the operator to manage gh configuration outside the shim\n"
            );
        }
    }
    assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");
    assert!(fixture.audit_records().is_empty());

    let approved = fixture.run(&["auth", "token"], &fixture.bound_project, true);
    assert_eq!(approved.status.code(), Some(73));
    assert!(approved.stderr.is_empty());
    assert_eq!(fixture.upstream_runs().as_deref(), Some("auth token\n"));
    let records = fixture.audit_records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        audit_action(records[0].clone(), &fixture.bound_project),
        json!({ "tuple": "auth token", "repository": null })
    );
}

#[test]
fn gh_shim_unmodelled_flag_before_the_verb_fails_closed_on_an_unbound_target() {
    let fixture = UnboundTargetFixture::new();
    // Without the flag this is a safe read; with a flag the shim does not
    // model, the verb it reads may not be the one upstream gh runs.
    let args = ["--future-global", "search", "issues", "flaky"];
    let refused = fixture.run(&args, &fixture.outside, false);
    assert_eq!(refused.status.code(), Some(86));
    assert!(
        String::from_utf8_lossy(&refused.stderr).starts_with("gh-shim: gh_shim_unbound_target: ")
    );
    assert_eq!(fixture.upstream_runs(), None, "upstream gh must not run");

    let plain = fixture.run(&args[1..], &fixture.outside, false);
    assert_eq!(plain.status.code(), Some(73));
    assert_eq!(
        fixture.upstream_runs().as_deref(),
        Some("search issues flaky\n")
    );
}
