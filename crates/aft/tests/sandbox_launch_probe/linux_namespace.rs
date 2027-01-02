use super::*;
use serde_json::json;

#[test]
fn native_linux_namespace_refusal_explains_the_unshare_limit() {
    let support = Command::new(aft_binary::source_binary())
        .args(["sandbox-launch", "--support"])
        .output()
        .expect("probe the native sandbox backend");
    let backend = serde_json::from_slice::<serde_json::Value>(&support.stdout)
        .map(|report| report["backend"].clone());
    if !matches!(
        backend.as_ref().map(serde_json::Value::as_str),
        Ok(Some("bwrap"))
    ) {
        assert_ne!(
            std::env::var("AFT_TEST_REQUIRE_BWRAP").as_deref(),
            Ok("1"),
            "bubblewrap required: {support:?}"
        );
        eprintln!("skipped active bubblewrap oracle: {support:?}");
        return;
    }

    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    for path in [&project, &storage, &home] {
        fs::create_dir(path).unwrap();
    }
    let mut aft = AftProcess::spawn_with_env(&[("HOME", home.as_os_str())]);
    let configured = aft.send(
        &json!({
            "id": "configure",
            "command": "configure",
            "harness": "opencode",
            "project_root": project,
            "storage_dir": storage,
            "bash_permissions": true,
            "config": user_config(json!({
                "bash": { "background": true, "rewrite": true },
                "sandbox": { "profile": { "worker": "strict", "head": "strict" } },
            })),
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "{configured:?}");

    let launch = aft.send(
        &json!({
            "id": "launch",
            "method": "bash",
            "session_id": "linux-namespace",
            "params": {
                "command": "LC_ALL=C unshare --user true",
                "background": true,
                "permissions_requested": true,
                "compressed": false,
            },
        })
        .to_string(),
    );
    assert_eq!(launch["success"], true, "{launch:?}");
    let task_id = launch["task_id"].as_str().expect("background task id");
    let deadline = Instant::now() + Duration::from_secs(10);
    let terminal = loop {
        let status = aft.send(
            &json!({
                "id": "status",
                "method": "bash_status",
                "session_id": "linux-namespace",
                "params": { "task_id": task_id },
            })
            .to_string(),
        );
        assert_eq!(status["success"], true, "{status:?}");
        match status["status"].as_str() {
            Some("completed" | "failed" | "killed" | "timed_out") => break status,
            _ => assert!(Instant::now() < deadline, "task did not finish: {status:?}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(terminal["status"], "failed", "{terminal:?}");
    assert_eq!(terminal["exit_code"], 1, "{terminal:?}");
    let output = terminal["output_preview"].as_str().unwrap();
    assert!(output.contains("No space left on device"), "{output}");
    assert!(output.trim_end().ends_with("The sandbox doesn't let a command create its own user namespace, which container builds need."), "{output}");
    assert!(aft.shutdown().success());
}
