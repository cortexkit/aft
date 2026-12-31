use super::*;

pub(super) async fn wait_for_report(fake: &FakeCingulate) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(10), fake.execution_reported.notified())
        .await
        .expect("Approvals receives an execution report");
    fake.calls("consent.report_execution")
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_foreground_reports_start_before_return_even_if_approvals_is_slow() {
    run_gated(false, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_background_reports_start_once() {
    run_gated(true, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_stopped_after_start_keeps_its_one_execution_report() {
    run_gated(false, true).await;
}

#[cfg(unix)]
async fn run_gated(background: bool, stop: bool) {
    use std::os::unix::fs::PermissionsExt;

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let release_report = Arc::new(tokio::sync::Notify::new());
    *f.fake.release_execution_report.lock().unwrap() = Some(release_report.clone());
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Strict;
        config.experimental_bash_background = true;
    });
    let identity = head(&f);
    let release_command = identity.project_root.join("release-command");
    let gate =
        aft_base::test_gate::gate_exists(&format!("'{}'", release_command.display()), "sleep 0.01");
    let script = identity.project_root.join("gated-fixture");
    std::fs::write(&script, format!("#!/bin/sh\n{gate}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let command = "./gated-fixture";
    let (mut completed, _touched) = submit_scoped_bash(
        &f,
        &identity,
        "escape-start",
        json!({
            "command": command, "permissions_granted": [command],
            "escape_sandbox": "Run until the test releases the command.",
            "background": background, "wait": !background,
        }),
    );
    let card = tokio::select! {
        card = wait_for_request(&f.fake) => card,
        done = completed.recv() => panic!("expected a card: {:?}", done.as_ref().map(|done| done.response_for_test())),
    };
    let card_key = card["sandbox_escape"]["call_key"].as_str().unwrap();
    f.fake
        .answer(card_key, answer(&card, "answered", Some("run_once")));
    let reports = wait_for_report(&f.fake).await;
    assert_eq!(
        reports,
        [json!({"elicitation_id":"el_1", "execution":"executed"})]
    );

    let registry = f.ctx.bash_background();
    let tasks = registry.list(0);
    assert_eq!(tasks.len(), 1);
    assert!(
        !tasks[0].info.status.is_terminal(),
        "command is still gated"
    );
    if !background {
        assert!(
            completed.try_recv().is_err(),
            "foreground command is still waiting"
        );
        let db = f.ctx.db().unwrap();
        let row = records::get(&db.lock().unwrap(), card_key)
            .unwrap()
            .unwrap();
        assert_eq!(
            row.exit_status, None,
            "a start report is not a command result"
        );
    }
    if stop {
        registry
            .kill(&tasks[0].info.task_id, &identity.session)
            .unwrap();
    } else {
        std::fs::write(release_command, "run").unwrap();
    }
    let done = escape_reply(completed).await;
    if stop {
        assert_eq!(done.response_for_test().data["status"], "killed");
    } else {
        assert!(
            done.response_for_test().success,
            "{:?}",
            done.response_for_test()
        );
    }
    if background {
        let final_task = wait_task(&f, &identity, done.response_for_test()).await;
        assert_eq!(final_task.exit_code, Some(0));
    }
    // The shell reply completed while Approvals was still holding its request.
    release_report.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(f.fake.calls("consent.report_execution"), reports);
}
