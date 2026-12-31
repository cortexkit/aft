//! A session stop also ends calls that still wait for their step's order.

use super::*;
use cortexkit_role_tool_provider::call::{step_body, CallStep};
use subc_protocol::call_mode::CallMode;

const OWNER: &str = "prefrontal";

fn head_scope() -> Value {
    json!({
        "owner": {"kind": "reserved", "module_id": OWNER},
        "ref": "head-a", "scope_epoch": 3, "kind": "head",
        "attributes": {"agent_id": "agent-a"},
        "owner_authorized": true,
    })
}

fn run_scope() -> Value {
    json!({
        "owner": {"kind": "reserved", "module_id": OWNER},
        "ref": "run-scope", "scope_epoch": 1, "kind": "ephemeral",
        "attributes": {"agent_id": "agent-a", "run_id": "run-1"},
        "parent": {"owner": {"kind": "reserved", "module_id": OWNER}, "ref": "head-a", "scope_epoch": 3},
        "parent_state": "linked",
        "owner_authorized": true,
    })
}

async fn bind_scoped(
    daemon: &mut Daemon,
    root: &Path,
    (channel, session): (u16, &str),
    principal: Principal,
    scope: Value,
    call_mode: Option<CallMode>,
) {
    let corr = u64::from(channel) + 100;
    let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
        route_channel: channel,
        epoch: 1,
        target: RouteTarget::ToolProvider {
            module_id: "aft".into(),
        },
        identity: subc_protocol::BindIdentity::new("runner", session),
        principal: Some(principal),
        consumer_capabilities: None,
        admission_facts: Default::default(),
        scope: Some(serde_json::from_value(scope).unwrap()),
        role_versions: Some(std::collections::BTreeMap::from([(
            "tool-provider".into(),
            "v1".into(),
        )])),
        call_mode,
    })
    .unwrap();
    crate::subc::stamp_bind_workdir_for_test(&mut bind, root);
    daemon.send(FrameType::Request, 0, corr, bind).await;
    let ack = daemon.reply(0, corr).await;
    assert!(
        matches!(
            serde_json::from_slice(&ack.body),
            Ok(ModuleControlResponse::RouteBindAck {})
        ),
        "bind refused: {}",
        String::from_utf8_lossy(&ack.body)
    );
}

struct Stop {
    _dir: tempfile::TempDir,
    root: ProjectRootId,
    file: PathBuf,
    ctx: Arc<AppContext>,
    daemon: Daemon,
}

impl Stop {
    async fn new(name: &str) -> Self {
        let (dir, root) = test_support::test_root(name);
        let ctx = test_support::test_ctx();
        let file = root.as_path().join("file.txt");
        std::fs::write(&file, "before-needle\n").unwrap();
        let daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
        Self {
            _dir: dir,
            root,
            file,
            ctx,
            daemon,
        }
    }

    async fn bind(&mut self, channel: u16, session: &str) {
        self.daemon
            .bind_session(self.root.as_path(), channel, true, session)
            .await;
        self.database_ready().await;
    }

    async fn database_ready(&self) {
        self.ctx
            .wait_for_database_settled(Instant::now() + Duration::from_secs(15))
            .await;
    }

    /// An edit at position 1 of a step whose position 0 has not finished.
    fn edit(call_key: Option<&str>) -> Value {
        let mut call = json!({"name":"edit", "arguments":{"path":"file.txt","edits":[{"oldString":"before-needle","newString":"after-needle"}]}});
        if let Some(key) = call_key {
            call["call_key"] = json!(key);
        }
        step_body(call, &CallStep::new("msg", 1, vec![0], vec![])).unwrap()
    }

    async fn wait_in_step(&self, channel: u16, corr: u64) {
        let order = self.daemon.metrics.step_order.clone();
        tokio::time::timeout(
            Duration::from_secs(1),
            order.wait_for_waiter(route_key(channel, 1), corr),
        )
        .await
        .expect("the call waits for its step");
    }

    async fn stop(&mut self, channel: u16, corr: u64) {
        self.daemon
            .send(
                FrameType::Request,
                channel,
                corr,
                stop_request(&format!("stop-{corr}")),
            )
            .await;
    }

    async fn replies<const N: usize>(&mut self, wanted: [(u16, u64); N]) -> [Value; N] {
        let mut found = HashMap::new();
        while found.len() < N {
            let frame = self.daemon.recv().await;
            let request = (frame.header.channel, frame.header.corr);
            if wanted.contains(&request) {
                let body: Value = serde_json::from_slice(&frame.body).unwrap();
                assert!(found.insert(request, body).is_none(), "one reply each");
            }
        }
        wanted.map(|request| found.remove(&request).unwrap())
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.file).unwrap()
    }

    async fn finish_unedited(self) {
        let file = self.file.clone();
        self.daemon.finish().await;
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "before-needle\n",
            "an edit sent before the stop ran after it"
        );
    }
}

#[tokio::test]
async fn stop_session_ends_a_call_waiting_for_its_step() {
    let mut s = Stop::new("stop-step").await;
    s.bind(1, "ledger-owner").await;
    s.daemon
        .send(FrameType::Request, 1, 21, Stop::edit(None))
        .await;
    s.stop(1, 22).await;
    let [edit, stopped] = s.replies([(1, 21), (1, 22)]).await;
    assert_eq!(edit["code"], "cancelled", "{edit}");
    assert_eq!(stopped["items"].as_array().unwrap().len(), 1, "{stopped}");
    assert_eq!(stopped["items"][0]["outcome"], "stopped", "{stopped}");
    s.finish_unedited().await;
}

#[tokio::test]
async fn stop_session_ends_a_keyed_call_waiting_for_its_step_and_refuses_its_resend() {
    let mut s = Stop::new("stop-keyed-step").await;
    s.bind(1, "ledger-owner").await;
    let edit = Stop::edit(Some("queued-edit"));
    s.daemon.send(FrameType::Request, 1, 21, edit.clone()).await;
    s.wait_in_step(1, 21).await;
    s.stop(1, 22).await;
    // The runner sends the same call again without waiting for an answer.
    s.daemon.send(FrameType::Request, 1, 23, edit).await;
    let [first, stopped, resent] = s.replies([(1, 21), (1, 22), (1, 23)]).await;
    assert_eq!(stopped["items"].as_array().unwrap().len(), 1, "{stopped}");
    assert_eq!(stopped["items"][0]["outcome"], "stopped", "{stopped}");
    for reply in [first, resent] {
        assert_eq!(reply["code"], "not_started", "{reply}");
        assert_eq!(reply["detail"]["reason"], "cancelled", "{reply}");
        assert_eq!(reply["detail"]["call_key"], "queued-edit", "{reply}");
    }
    s.finish_unedited().await;
}

#[tokio::test]
async fn stop_session_ends_a_call_whose_key_is_still_being_checked() {
    let mut s = Stop::new("stop-key-check").await;
    s.bind(1, "ledger-owner").await;
    let release = hold_lane(&s.daemon.executor, &s.root, Lane::CallLedger).await;
    let edit = Stop::edit(Some("unchecked-edit"));
    s.daemon.send(FrameType::Request, 1, 21, edit.clone()).await;
    s.stop(1, 22).await;
    // The answered ping shows that the stop was handled before the check ends.
    s.daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
    s.daemon.reply(0, 1000).await;
    release.send(()).unwrap();
    let [first, stopped] = s.replies([(1, 21), (1, 22)]).await;
    assert_eq!(first["code"], "not_started", "{first}");
    assert_eq!(stopped["items"][0]["outcome"], "stopped", "{stopped}");
    s.daemon.send(FrameType::Request, 1, 23, edit).await;
    let [resent] = s.replies([(1, 23)]).await;
    assert_eq!(resent["code"], "not_started", "{resent}");
    s.finish_unedited().await;
}

#[tokio::test]
async fn stop_session_gives_a_resend_the_result_its_key_already_has() {
    let mut s = Stop::new("stop-finished-key").await;
    s.bind(1, "ledger-owner").await;
    let edit = Stop::edit(Some("finished-edit"));
    s.daemon.send(FrameType::Request, 1, 21, edit.clone()).await;
    // Nothing settles position 0, so the edit runs after the longest wait.
    let [done] = s.replies([(1, 21)]).await;
    assert_eq!(done["isError"], false, "{done}");
    assert_eq!(s.text(), "after-needle\n");

    let release = hold_lane(&s.daemon.executor, &s.root, Lane::CallLedger).await;
    s.daemon.send(FrameType::Request, 1, 23, edit).await;
    s.stop(1, 22).await;
    s.daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
    s.daemon.reply(0, 1000).await;
    release.send(()).unwrap();
    let [stopped, resent] = s.replies([(1, 22), (1, 23)]).await;
    assert_eq!(resent["content"], done["content"], "{resent}");
    assert_eq!(stopped, json!({"items": []}), "nothing was stopped");
    s.daemon.finish().await;
}

#[tokio::test]
async fn stop_session_returns_a_result_acknowledged_after_its_key_was_looked_up() {
    use crate::db::call_ledger as ledger;

    let mut s = Stop::new("stop-acknowledged-key").await;
    s.bind(1, "ledger-owner").await;
    let edit = Stop::edit(Some("acknowledged-edit"));
    s.daemon.send(FrameType::Request, 1, 21, edit.clone()).await;
    let [done] = s.replies([(1, 21)]).await;
    assert_eq!(done["isError"], false, "{done}");

    let release = hold_lane(&s.daemon.executor, &s.root, Lane::CallLedger).await;
    s.daemon.send(FrameType::Request, 1, 23, edit).await;
    s.daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
    s.daemon.reply(0, 1000).await;
    // An acknowledgement deletes the row between the lookup and the stop's job.
    let key = ledger::Key {
        carrier: "direct".into(),
        call_key: "acknowledged-edit".into(),
    };
    let acknowledged = key.clone();
    let deleted = s.daemon.executor.submit_async(
        s.root.clone(),
        Lane::CallLedger,
        "acknowledge".into(),
        Box::new(move |ctx| {
            let db = ctx.db().unwrap();
            let deleted = ledger::drop_entry(&db.lock().unwrap(), &acknowledged).unwrap();
            Response::success("acknowledge", json!({"deleted": deleted}))
        }),
    );
    s.stop(1, 22).await;
    s.daemon.send(FrameType::Ping, 0, 1001, Value::Null).await;
    s.daemon.reply(0, 1001).await;
    release.send(()).unwrap();
    let [stopped, resent] = s.replies([(1, 22), (1, 23)]).await;
    assert_eq!(deleted.await.unwrap().data["deleted"], true);
    assert_eq!(resent["content"], done["content"], "{resent}");
    assert_eq!(stopped, json!({"items": []}), "nothing was stopped");
    let row = ledger::get(&s.ctx.db().unwrap().lock().unwrap(), &key).unwrap();
    assert!(row.is_none(), "a cancelled row contradicts the reply");
    s.daemon.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_a_shell_does_not_start_the_edit_behind_it() {
    let mut s = Stop::new("stop-shell-step").await;
    s.daemon
        .bind_with_scope(s.root.as_path(), 1, true, "ledger-owner", None)
        .await;
    s.database_ready().await;
    let shell = step_body(
        json!({"name":"bash", "preset":"head", "arguments":{"command":"touch started; sleep 60"}}),
        &CallStep::new("msg", 0, vec![], vec![]),
    )
    .unwrap();
    s.daemon.send(FrameType::Request, 1, 20, shell).await;
    let started = s.root.as_path().join("started");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("shell started");
    s.daemon
        .send(FrameType::Request, 1, 21, {
            let mut edit = Stop::edit(None);
            edit["preset"] = json!("head");
            edit
        })
        .await;
    s.stop(1, 22).await;
    let [_, edit, stopped] = s.replies([(1, 20), (1, 21), (1, 22)]).await;
    assert_eq!(edit["code"], "cancelled", "{edit}");
    assert!(stopped["items"].as_array().unwrap().len() >= 2, "{stopped}");
    s.finish_unedited().await;
}

#[tokio::test]
async fn stop_session_leaves_another_sessions_waiting_call_alone() {
    let mut s = Stop::new("stop-other-step").await;
    s.bind(1, "stopped").await;
    s.bind(2, "working").await;
    s.daemon
        .send(FrameType::Request, 2, 21, Stop::edit(None))
        .await;
    s.stop(1, 22).await;
    let [edit, stopped] = s.replies([(2, 21), (1, 22)]).await;
    assert_eq!(edit["isError"], false, "{edit}");
    assert_eq!(stopped, json!({"items": []}));
    assert_eq!(s.text(), "after-needle\n");
    s.daemon.finish().await;
}

/// A code-mode program's call waits on the run's own route. Which session it
/// works for is only known once the call leaves the step gate.
#[tokio::test]
async fn stopping_a_session_refuses_its_programs_call_waiting_for_a_step() {
    let mut s = Stop::new("stop-program-step").await;
    let root = s.root.as_path().to_owned();
    let owner = (1, "owner-session");
    bind_scoped(
        &mut s.daemon,
        &root,
        owner,
        Principal::Direct,
        head_scope(),
        None,
    )
    .await;
    let run = (9, "run-session");
    let basal = Principal::Reserved {
        module_id: "basal".into(),
    };
    bind_scoped(
        &mut s.daemon,
        &root,
        run,
        basal,
        run_scope(),
        Some(CallMode::Codemode),
    )
    .await;
    s.database_ready().await;
    let mut edit = Stop::edit(None);
    edit["preset"] = json!("head");
    s.daemon.send(FrameType::Request, 9, 21, edit).await;
    s.stop(1, 22).await;
    let [edit, _] = s.replies([(9, 21), (1, 22)]).await;
    assert_eq!(edit["code"], "not_started", "{edit}");
    assert_eq!(edit["detail"]["reason"], "cancelled", "{edit}");
    s.finish_unedited().await;
}
