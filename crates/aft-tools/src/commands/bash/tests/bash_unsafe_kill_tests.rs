use super::*;
use crate::sandbox_spawn::SpawnPlan;
use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;

/// The tests also replace process creation with a refusal. Should both fail,
/// pkill only reports an error, because this user doesn't exist.
const COMMAND: &str = "touch started; pkill -u aft-test-no-such-user";

/// Every launch form is refused with the same reply, twice with the same
/// request id, and leaves neither a started command nor a task record.
fn refused_in_every_launch_form(worker: bool) {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = spawn_test_context(project.path(), storage.path());
    for launch in [
        json!({}),
        json!({"background": true}),
        json!({"pty": true}),
        json!({"escape_sandbox": "End my own server"}),
        // The reply doesn't change once the user has allowed the command.
        json!({"permissions_requested": true, "permissions_granted": ["pkill *", "touch *"]}),
    ] {
        let mut request = spawn_test_request("unsafe-kill", COMMAND, false);
        request.params[crate::protocol::WORKER_SESSION_FIELD] = json!(worker);
        for (name, value) in launch.as_object().unwrap() {
            request.params["params"][name] = value.clone();
        }
        for _ in 0..2 {
            let response =
                with_spawn_plan_for_test(SpawnPlan::refused_for_test("test_no_execution"), || {
                    handle(&request, &ctx)
                });
            assert!(!response.success, "{launch}");
            assert_eq!(response.data["code"], "unsafe_kill_refused", "{launch}");
            assert_eq!(
                response.data["message"],
                "AFT stopped this pkill before it ran: it would end every program of this user. End your own process by its number.",
                "{launch}"
            );
            assert!(response.data.get("task_id").is_none(), "{launch}");
        }
    }
    assert!(!project.path().join("started").exists());
    assert!(!storage.path().join("bash-tasks").exists());
}

#[test]
fn unsafe_kill_is_refused_for_a_main_agent_before_anything_starts() {
    refused_in_every_launch_form(false);
}

#[test]
fn unsafe_kill_is_refused_for_a_worker_before_anything_starts() {
    refused_in_every_launch_form(true);
}

#[test]
fn unsafe_kill_check_leaves_runon_powershell_and_safe_commands_alone() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = spawn_test_context(project.path(), storage.path());
    let mut runon = spawn_test_request("unsafe-kill-runon", COMMAND, false);
    runon.params["params"]["runon"] = json!("linux");
    let mut shell = spawn_test_request("unsafe-kill-powershell", COMMAND, false);
    shell.params["params"]["shell"] = json!("powershell");
    let mut tool = spawn_test_request("unsafe-kill-powershell-tool", COMMAND, false);
    tool.command = "powershell".into();
    let safe = spawn_test_request("unsafe-kill-safe", "echo 'pkill 0'", false);
    for (request, code) in [
        (runon, Some("remote_run_refused")),
        (shell, None),
        (tool, None),
        (safe, Some("test_no_execution")),
    ] {
        let response =
            with_spawn_plan_for_test(SpawnPlan::refused_for_test("test_no_execution"), || {
                handle(&request, &ctx)
            });
        assert_ne!(
            response.data["code"], "unsafe_kill_refused",
            "{}",
            request.id
        );
        if let Some(code) = code {
            assert_eq!(response.data["code"], code, "{}", request.id);
        }
    }
    assert!(!project.path().join("started").exists());
}
