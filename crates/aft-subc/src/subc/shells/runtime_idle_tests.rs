use super::*;
use crate::bash_background::persistence::{read_task_at, write_task_at, ResolvedTask};
use crate::subc::wire::WriterFrame;

fn replace_command(ctx: &crate::context::AppContext, task: &ResolvedTask, command: &str) {
    let mut metadata = read_task_at(task).unwrap();
    metadata.command = command.into();
    write_task_at(task, &metadata).unwrap();
    let db = ctx.db().unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &metadata.to_bash_task_row("test", &task.paths).unwrap(),
    )
    .unwrap();
}

pub(super) async fn receive(
    output: &mut tokio::sync::mpsc::Receiver<WriterFrame>,
    corr: u64,
    ty: FrameType,
) -> Value {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let frame = output.recv().await.expect("shells writer closed");
            if frame.header.corr == corr && frame.header.ty == FrameType::Error {
                panic!(
                    "shells request {corr} failed: {}",
                    String::from_utf8_lossy(frame.body())
                );
            }
            if frame.header.corr == corr && frame.header.ty == ty {
                return serde_json::from_slice(frame.body()).unwrap();
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("shells request {corr} did not produce {ty:?}"))
}

pub(super) async fn request(
    service: &Arc<Service>,
    tx: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    identity: &ManagementIdentity,
    corr: u64,
    method: &str,
) {
    let frame = Frame::build(
        FrameType::Request,
        subc_protocol::Flags(0),
        41,
        1,
        corr,
        Vec::new(),
    )
    .unwrap();
    service
        .dispatch(
            tx,
            metrics,
            &frame,
            identity,
            &json!({"method":method,"params":{}}),
        )
        .await
        .unwrap();
}

pub(super) async fn settled_calls(service: &Service) -> u64 {
    let _refresh = service.refresh_gate.lock().await;
    // The per-service counter keeps collections in concurrently running
    // fixtures from affecting the idle assertions.
    service.collect_calls.load(Ordering::Relaxed)
}

#[tokio::test(start_paused = true)]
async fn shells_v1_watch_ticks_sample_retired_and_running_output_without_a_wake() {
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;

    let (dir, ctx, executor, app) = status_context();
    let registry = ctx.bash_background();
    let (_, _, retired) = captured(dir.path(), b"initial\n", false, true);
    let (_, _, running) = captured(dir.path(), b"initial\n", false, false);
    let retired_metadata = read_task_at(&retired).unwrap();
    assert!(retired_metadata.is_terminal());
    registry
        .insert_shell_fixture(retired_metadata, retired.paths.clone())
        .unwrap();
    let running_metadata = read_task_at(&running).unwrap();
    registry
        .insert_shell_fixture(running_metadata, running.paths.clone())
        .unwrap();
    assert!(!registry.watchdog_started_for_test());
    let indexed = registry.running_tasks();
    assert_eq!(indexed.len(), 1);
    let live_running = registry.task_for_test(&running.paths.task_id).unwrap();
    assert!(Arc::ptr_eq(&indexed[0], &live_running));

    // Only timer ticks may refresh these rows. Unrelated tests can publish
    // process-wide metadata and store revisions, so isolate both signals.
    let (_changes, rx) = watch::channel(0);
    let service = Service::with_changes(app, executor, rx, Some((0, 0)));
    let _stop = service.stop.clone().drop_guard();
    let identity = ManagementIdentity {
        principal: Some(subc_protocol::Principal::Direct),
        operator_app: Some(subc_protocol::peer::OperatorApp::new("alfonso-desktop", 42)),
        ..Default::default()
    };
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut output) = tokio::sync::mpsc::channel(32);
    request(&service, &tx, &metrics, &identity, 1, "shells.watch").await;
    let first = receive(&mut output, 1, FrameType::StreamData).await;
    assert_eq!(first["type"], "resync");
    let mut pending = BTreeMap::new();
    for (task, state, extra) in [
        (&retired, "ended", &b"late\n"[..]),
        (&running, "running", &b"progress\n"[..]),
    ] {
        let id = &task.paths.task_id;
        let row = first["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["task_id"] == *id)
            .expect("task is listed on the first frame");
        assert_eq!(row["output_bytes"]["stdout"], 8);
        assert_eq!(row["state"], state);
        assert!(!service.sources.read().await[id].is_persisted());
        pending.insert(id.as_str(), 8 + extra.len() as u64);
        // A descendant can still hold stdout open after its shell has exited.
        super::cache::append(&task.paths.stdout, extra);
    }
    assert_eq!(service.sources.read().await.len(), 2);

    let updated = tokio::time::timeout(Duration::from_secs(15), async {
        while !pending.is_empty() {
            let frame = receive(&mut output, 1, FrameType::StreamData).await;
            if frame["type"] == "upsert" {
                let row = &frame["row"];
                let id = row["task_id"].as_str().unwrap();
                if let Some(expected) = pending.get(id) {
                    if row["output_bytes"]["stdout"] == *expected {
                        pending.remove(id);
                    }
                }
            }
        }
    })
    .await;
    assert!(
        updated.is_ok(),
        "watch missed stdout appends after five timer ticks: {pending:?}"
    );
    assert!(service.cancel(route_key(41, 1), 1).await);
}

#[tokio::test]
async fn shells_v1_last_watch_stops_collection_and_reopens_with_current_first_frame() {
    let (dir, ctx, executor, app) = status_context();
    let (_, _, task) = captured(dir.path(), b"initial\n", false, true);
    replace_command(&ctx, &task, "printf before");
    let service = Service::new(app, executor);
    let _stop = service.stop.clone().drop_guard();
    let identity = ManagementIdentity {
        principal: Some(subc_protocol::Principal::Direct),
        operator_app: Some(subc_protocol::peer::OperatorApp::new("alfonso-desktop", 42)),
        ..Default::default()
    };
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut output) = tokio::sync::mpsc::channel(32);

    request(&service, &tx, &metrics, &identity, 1, "shells.watch").await;
    let first = receive(&mut output, 1, FrameType::StreamData).await;
    assert_eq!(first["type"], "resync");
    assert_eq!(first["rows"][0]["command"], "printf before");
    let initial_calls = settled_calls(&service).await;
    replace_command(&ctx, &task, "printf while-watched");
    aft_engine::test_bridge::bash_remote::shell_metadata::facts_changed();
    let changed = receive(&mut output, 1, FrameType::StreamData).await;
    assert_eq!(changed["type"], "upsert");
    assert_eq!(changed["row"]["command"], "printf while-watched");
    assert!(settled_calls(&service).await > initial_calls);

    // Queue a background refresh behind the collection gate, then close the
    // final viewer before releasing it. Waiting work must recheck the viewer.
    let gate = service.refresh_gate.lock().await;
    let before_close = service.collect_calls.load(Ordering::Relaxed);
    let queued_service = service.clone();
    let queued = tokio::spawn(async move {
        queued_service
            .refresh_if_subscribed(SampleRows::Requested)
            .await
    });
    tokio::task::yield_now().await;
    assert!(service.cancel(route_key(41, 1), 1).await);
    drop(gate);
    queued.await.unwrap();
    assert_eq!(settled_calls(&service).await, before_close);
    assert!(service.subscriptions.lock().await.is_empty());
    let cached_key = lock_facts(&service.db_facts).key.clone();
    assert!(cached_key.is_some());

    replace_command(&ctx, &task, "printf while-idle");
    aft_engine::test_bridge::bash_remote::shell_metadata::facts_changed();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        settled_calls(&service).await,
        before_close,
        "metadata and timer wakes collected without a viewer"
    );
    assert!(
        lock_facts(&service.db_facts).key == cached_key,
        "idle service discarded its warm facts"
    );

    request(&service, &tx, &metrics, &identity, 2, "shells.list").await;
    let listed = receive(&mut output, 2, FrameType::Response).await;
    assert_eq!(listed["result"]["rows"][0]["command"], "printf while-idle");
    let after_list = settled_calls(&service).await;
    assert_eq!(after_list, before_close + 1);
    aft_engine::test_bridge::bash_remote::shell_metadata::facts_changed();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        settled_calls(&service).await,
        after_list,
        "list left background collection enabled"
    );

    replace_command(&ctx, &task, "printf reopened");
    // With the periodic driver stopped, only the request's direct refresh can
    // make the first frame current; it cannot be rescued by the next tick.
    service.stop();
    service.driver_done.cancelled().await;
    request(&service, &tx, &metrics, &identity, 3, "shells.watch").await;
    let reopened = receive(&mut output, 3, FrameType::StreamData).await;
    assert_eq!(reopened["type"], "resync");
    assert_eq!(reopened["rows"][0]["command"], "printf reopened");
    assert_eq!(settled_calls(&service).await, after_list + 1);
    assert!(service.cancel(route_key(41, 1), 3).await);
}

/// Reads the list row of the only running task from a list reply or a watch's
/// first frame.
fn listed_stdout(rows: &Value) -> u64 {
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    rows[0]["output_bytes"]["stdout"].as_u64().unwrap()
}

/// Subscribing to metadata changes, as the service does from its creation, is
/// not watching: only an app's subscription makes the watchdog sample output.
/// Output written between two watches shows on the next list, status and watch
/// although no watchdog pass saw it.
#[tokio::test]
async fn shells_v1_only_subscribed_apps_make_the_watchdog_sample_output() {
    use aft_engine::test_bridge::bash_remote::{BgTaskRegistryTestExt as _, BgTaskTestExt as _};

    let (dir, ctx, executor, app) = status_context();
    let registry = ctx.bash_background();
    let (_, _, running) = captured(dir.path(), b"one\n", false, false);
    let metadata = read_task_at(&running).unwrap();
    registry
        .insert_shell_fixture(metadata, running.paths.clone())
        .unwrap();
    // This test plays the watchdog, so no real pass can rescue a stale read.
    assert!(!registry.watchdog_started_for_test());
    let live = registry.task_for_test(&running.paths.task_id).unwrap();
    let watchdog_pass = || {
        if registry.shells_watched() {
            registry.note_shell_output(&live);
        }
    };

    let (_changes, rx) = watch::channel(0);
    let service = Service::with_changes(app, executor, rx, Some((0, 0)));
    // Only the requests below may refresh the rows.
    service.stop();
    service.driver_done.cancelled().await;
    let identity = ManagementIdentity {
        principal: Some(subc_protocol::Principal::Direct),
        operator_app: Some(subc_protocol::peer::OperatorApp::new("alfonso-desktop", 42)),
        ..Default::default()
    };
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut output) = tokio::sync::mpsc::channel(32);
    assert!(!registry.shells_watched());
    watchdog_pass();
    assert_eq!(live.shell_output_revision(), None);

    request(&service, &tx, &metrics, &identity, 1, "shells.watch").await;
    let first = receive(&mut output, 1, FrameType::StreamData).await;
    assert_eq!(listed_stdout(&first["rows"]), 4);
    assert!(registry.shells_watched());
    watchdog_pass();
    assert!(service.cancel(route_key(41, 1), 1).await);
    assert!(!registry.shells_watched());

    super::cache::append(&running.paths.stdout, b"two\n");
    watchdog_pass();
    request(&service, &tx, &metrics, &identity, 2, "shells.list").await;
    let listed = receive(&mut output, 2, FrameType::Response).await;
    assert_eq!(listed_stdout(&listed["result"]["rows"]), 8);
    assert!(!registry.shells_watched(), "a list is not a lasting viewer");

    super::cache::append(&running.paths.stdout, b"three\n");
    watchdog_pass();
    request(&service, &tx, &metrics, &identity, 3, "aft.status").await;
    receive(&mut output, 3, FrameType::Response).await;
    let rows = service.state.read().await.rows.clone();
    assert_eq!(rows[&running.paths.task_id].output_bytes.stdout, 14);

    super::cache::append(&running.paths.stdout, b"four\n");
    watchdog_pass();
    request(&service, &tx, &metrics, &identity, 4, "shells.watch").await;
    let reopened = receive(&mut output, 4, FrameType::StreamData).await;
    assert_eq!(listed_stdout(&reopened["rows"]), 19);

    // A list while that app watches also reads past the last watchdog pass.
    watchdog_pass();
    super::cache::append(&running.paths.stdout, b"five\n");
    request(&service, &tx, &metrics, &identity, 5, "shells.list").await;
    let listed = receive(&mut output, 5, FrameType::Response).await;
    assert_eq!(listed_stdout(&listed["result"]["rows"]), 24);

    service.drain().await;
    assert!(
        !registry.shells_watched(),
        "a drained service still watches"
    );
}
