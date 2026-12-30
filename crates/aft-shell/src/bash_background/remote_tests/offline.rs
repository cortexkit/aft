use super::*;
use crate::bash_background::{remote_for_runon, with_remote_policy, HardKill, RemoteLaunch};
use crate::exec_remote::wire_fixture::{daemon_with_capabilities, Daemon};

const CLAIMS: &[&str] = &[
    exec::CAPABILITY,
    exec::types::SUBMISSION_KEY_CAPABILITY,
    exec::types::NETWORK_OFFLINE_CAPABILITY,
];

fn offline_launch(daemon: &Daemon) -> RemoteLaunch {
    let mut defaults = launch(daemon.connection.clone());
    defaults.params.remote_exec.as_mut().unwrap().default_demand = Some("linux,offline".into());
    let mut config = crate::config::Config::default();
    config.remote_exec.enabled = true;
    with_remote_policy(Some(defaults), || {
        remote_for_runon(&config, "", false, false).unwrap()
    })
}

#[tokio::test]
async fn runon_offline_survives_a_keyed_retry_after_losing_the_reply() {
    let daemon = daemon_with_capabilities(
        Script::Submission {
            never_accepted: true,
            mismatch: false,
            always_unknown: false,
            disconnect: true,
        },
        CLAIMS,
        2,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = start_with_launch(
        &registry,
        dir.path(),
        offline_launch(&daemon),
        HardKill::After(Duration::from_secs(30)),
    );
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    let runs = submission_runs(&daemon);
    assert_eq!(runs.len(), 3);
    assert!(runs[0]["submission_key"].is_string());
    assert_eq!(runs[0]["submission_key"], runs[1]["submission_key"]);
    assert_ne!(runs[1]["submission_key"], runs[2]["submission_key"]);
    for request in runs {
        assert_eq!(request["network"], "offline");
    }
}

#[tokio::test]
async fn runon_offline_reattaches_after_restart_without_changing_the_request() {
    let daemon = daemon_with_capabilities(
        Script::Submission {
            never_accepted: false,
            mismatch: false,
            always_unknown: false,
            disconnect: false,
        },
        CLAIMS,
        2,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    stopped_draining_roots()
        .lock()
        .unwrap()
        .insert(dir.path().into());
    let old = registry();
    let task_id = start_with_launch(
        &old,
        dir.path(),
        offline_launch(&daemon),
        HardKill::After(Duration::from_secs(30)),
    );
    remote_worker_exited(&task_id).await;
    let task = old.task(&task_id).unwrap();
    let saved = read_task(&task.paths.json).unwrap().remote.unwrap();
    assert_eq!(saved.last_seq, Some(1));
    assert!(saved.requested_offline);
    assert!(saved.accepted);
    assert!(!saved.granted_network);
    drop(task);
    drop(old);

    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    let done = terminal(&restarted, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    assert!(done.output_preview.contains(", offline)"), "{done:?}");
    assert!(!done.output_preview.contains("did not grant"), "{done:?}");
    let mut runs = submission_runs(&daemon);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0]["network"], "offline");
    assert_eq!(runs[1]["network"], "offline");
    assert_eq!(
        runs[1].as_object_mut().unwrap().remove("resume_from_seq"),
        Some(serde_json::json!(1))
    );
    assert_eq!(runs[0], runs[1]);
}

#[test]
fn runon_network_unknown_outcome_uses_the_request_and_acceptance() {
    for (outbound, offline, accepted, safe) in [
        (true, false, false, false),
        (false, false, false, false),
        (false, false, true, true),
        (false, true, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, _) =
            persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "printf unused");
        let task = registry.task(&task_id).unwrap();
        {
            let mut state = task.state.lock().unwrap();
            let remote = state.metadata.remote.as_mut().unwrap();
            remote.job_id = None;
            remote.explicit_runon = true;
            remote.requested_network = outbound;
            remote.requested_offline = offline;
            remote.accepted = accepted;
        }
        registry.remote_terminal(&task, Verdict::OutcomeUnknown, None);
        let done = registry.observed_status(&task_id, "session", 8192).unwrap();
        assert_eq!(
            done.output_preview.contains("rerunning is safe"),
            safe,
            "{done:?}"
        );
        assert_eq!(
            done.output_preview.contains("check before rerunning"),
            !safe,
            "{done:?}"
        );
    }
}
