use super::*;
#[cfg(unix)]
use cortexkit_role_tool_provider::stop_session::SessionKey;

#[cfg(unix)]
#[tokio::test]
async fn stop_session_still_kills_saved_shell_found_after_reply_deadline() {
    use crate::bash_background::persistence::read_task;
    use crate::protocol::BgTaskStatus;
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let storage = dir.path().join("storage");
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.clone()),
            harness: Some(crate::harness::Harness::Runner),
            experimental_bash_background: true,
            ..Default::default()
        },
    );
    ctx.update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
    let key = SessionKey::new("direct", "runner", "saved-after-deadline");
    let principal = AuthenticatedPrincipal::RouteBind {
        trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
        route_channel: 1,
        route_epoch: 1,
        project_root: root,
        harness: key.harness.clone(),
        session_id: key.session.clone(),
        principal_id: Some(key.principal.clone()),
    };
    let request = serde_json::from_value(
        json!({"id":"saved", "command":"bash", "session_id":key.session,
            "params":{"command":"sleep 20", "description":"Saved shell", "background":true}}),
    )
    .unwrap();
    let launched = crate::sandbox_spawn::with_authenticated_principal(principal, || {
        crate::commands::bash::handle(&request, &ctx)
    });
    assert!(launched.success, "{launched:?}");
    let task = launched.data["task_id"].as_str().unwrap();
    let record = ctx
        .bash_background()
        .task_json_path(task, &key.session)
        .unwrap();
    ctx.bash_background().detach();
    let (entered, waiting) = oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    let stopping = tokio::spawn(stop_shells_before_saved(
        Arc::new(Executor::new()),
        storage,
        key,
        crate::bash_background::persistence::unix_millis(),
        tokio::time::Instant::now() + Duration::from_millis(100),
        Vec::new(),
        StopWitnesses::default(),
        move || {
            let _ = entered.send(());
            let _ = held.recv_timeout(Duration::from_secs(10));
        },
    ));
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    let receipt = stopping.await.unwrap();
    assert!(receipt
        .items
        .iter()
        .any(|item| item.reason.as_deref()
            == Some("AFT could not finish checking for running tasks.")));
    assert_eq!(read_task(&record).unwrap().status, BgTaskStatus::Running);

    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if read_task(&record).is_ok_and(|record| record.status == BgTaskStatus::Killed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("saved discovery and its kill continue after returning the receipt");
}
