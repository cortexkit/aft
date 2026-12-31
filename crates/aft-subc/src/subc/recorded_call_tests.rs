//! A keyed call leaves the frame loop to be recorded in the call ledger and
//! enters it a second time to be dispatched. These tests change something
//! between those two passes: the call must still end with exactly one answer.

use super::*;
use subc_protocol::call_mode::CallMode;

#[path = "edge_program_job_tests.rs"]
mod edge_program_job_tests;

const OWNER: &str = "prefrontal";
/// The routes `codemode_fixture` opens: the owner's own, and its program's.
const WORKER: u16 = 1;
const PROGRAM: u16 = 9;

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

fn worker_scope() -> Value {
    json!({
        "owner": {"kind": "reserved", "module_id": OWNER},
        "ref": "worker-a", "scope_epoch": 5, "kind": "worker",
        "parent": {"owner": {"kind": "reserved", "module_id": OWNER}, "ref": "head-a", "scope_epoch": 3},
        "parent_state": "linked",
        "owner_authorized": true,
    })
}

fn worker_run_scope() -> Value {
    json!({
        "owner": {"kind": "reserved", "module_id": OWNER},
        "ref": "worker-run-scope", "scope_epoch": 1, "kind": "ephemeral",
        "attributes": {"on_behalf_of_agent": "agent-a", "run_id": "run-w"},
        "parent": {"owner": {"kind": "reserved", "module_id": OWNER}, "ref": "worker-a", "scope_epoch": 5},
        "parent_state": "linked",
        "owner_authorized": true,
    })
}

/// What a route declares when it opens, besides its principal and session.
#[derive(Default)]
struct Declares {
    scope: Option<Value>,
    call_mode: Option<CallMode>,
    capabilities: &'static [&'static str],
}

async fn bind_route(
    daemon: &mut Daemon,
    root: &Path,
    channel: u16,
    session: &str,
    principal: Principal,
    declares: Declares,
) {
    let corr = u64::from(channel) + 100;
    let capabilities = declares.capabilities.iter().map(|c| c.to_string());
    let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
        route_channel: channel,
        epoch: 1,
        target: RouteTarget::ToolProvider {
            module_id: "aft".into(),
        },
        identity: subc_protocol::BindIdentity::new("runner", session),
        principal: Some(principal),
        consumer_capabilities: Some(capabilities.collect()),
        admission_facts: Default::default(),
        scope: declares
            .scope
            .map(|scope| serde_json::from_value(scope).unwrap()),
        role_versions: Some(std::collections::BTreeMap::from([(
            "tool-provider".into(),
            "v1".into(),
        )])),
        call_mode: declares.call_mode,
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

async fn bind_run(daemon: &mut Daemon, root: &Path, channel: u16, run: Value) {
    let basal = Principal::Reserved {
        module_id: "basal".into(),
    };
    let declares = Declares {
        scope: Some(run),
        call_mode: Some(CallMode::Codemode),
        ..Declares::default()
    };
    bind_route(daemon, root, channel, "run-session", basal, declares).await;
}

fn served_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "configure" => crate::commands::configure::handle_configure(&request, ctx),
        "read" => Response::success(request.id, json!({"content": "served"})),
        other => panic!("unexpected tool dispatch: {other}"),
    }
}

/// A daemon that pauses each recorded call before it is dispatched.
async fn gated_daemon(
    root: &ProjectRootId,
    ctx: &Arc<AppContext>,
    subc_ops: &[&str],
) -> (Daemon, Arc<tool_provider::AdmissionHandoffGate>) {
    let handoff = Arc::new(tool_provider::AdmissionHandoffGate::default());
    let mut ack = service_requirements::supported_service_ack();
    ack.subc_ops.extend(subc_ops.iter().map(|op| (*op).into()));
    let daemon = Daemon::start_inner(
        root.as_path(),
        ctx,
        json!(ack),
        served_dispatch,
        false,
        Some(EdgeGates {
            writer: Arc::default(),
            handoff: handoff.clone(),
            hooks: stall_watchdog::FrameLoopTestHooks {
                before_turn_work: None,
                metrics: Arc::new(DispatchPathMetrics::new()),
                config: None,
                before_speech_open: None,
                before_frame: Arc::new(|| {}),
                writer_setup: None,
            },
        }),
        None,
    )
    .await;
    (daemon, handoff)
}

async fn codemode_fixture(
    root: &ProjectRootId,
    ctx: &Arc<AppContext>,
    subc_ops: &[&str],
    (owner, run): (Value, Value),
) -> (Daemon, Arc<tool_provider::AdmissionHandoffGate>) {
    let (mut daemon, handoff) = gated_daemon(root, ctx, subc_ops).await;
    let declares = Declares {
        scope: Some(owner),
        ..Declares::default()
    };
    let (path, principal) = (root.as_path(), Principal::Direct);
    bind_route(
        &mut daemon,
        path,
        WORKER,
        "owner-session",
        principal,
        declares,
    )
    .await;
    bind_run(&mut daemon, root.as_path(), PROGRAM, run).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    (daemon, handoff)
}

fn program_read(preset: &str) -> Value {
    json!({"name":"read", "preset":preset, "arguments":{"path":"README.md"}, "call_key":"program-read"})
}

async fn wait_admitted(handoff: &tool_provider::AdmissionHandoffGate) {
    tokio::time::timeout(Duration::from_secs(30), handoff.entered.notified())
        .await
        .expect("the program's keyed call was durably admitted");
}

/// The reply to `(channel, corr)`. Meanwhile a scope AFT asks about is reported
/// as ended if it is `ended`, and as live otherwise.
async fn reply_describing(
    daemon: &mut Daemon,
    (channel, corr): (u16, u64),
    scopes: &[Value],
    ended: &str,
) -> Frame {
    loop {
        let frame = daemon.recv().await;
        if (frame.header.channel, frame.header.corr) == (channel, corr) {
            return frame;
        }
        answer_describe(daemon, &frame, scopes, ended).await;
    }
}

/// Answer the frame if it is AFT's question about a scope.
async fn answer_describe(
    daemon: &mut Daemon,
    frame: &Frame,
    scopes: &[Value],
    ended: &str,
) -> bool {
    let Ok(ask) = serde_json::from_slice::<Value>(&frame.body) else {
        return false;
    };
    if frame.header.channel != 0 || ask["op"] != "scope.describe" {
        return false;
    }
    let scope = scopes
        .iter()
        .find(|scope| scope["ref"] == ask["ref"])
        .unwrap_or_else(|| panic!("unexpected scope: {ask}"));
    let live = scope["ref"] != ended;
    let mut answer = json!({
        "op": "scope.describe", "status": if live { "live" } else { "ended" },
        "scope_epoch": scope["scope_epoch"], "owner_synced": true,
        "owner_configured": true, "daemon_incarnation": "test-daemon",
    });
    if live {
        answer["scope"] = scope.clone();
    }
    daemon
        .send(FrameType::Response, 0, frame.header.corr, answer)
        .await;
    true
}

/// Close route `channel` and wait until the frame loop has handled it.
async fn close_route(daemon: &mut Daemon, channel: u16, corr: u64) {
    daemon
        .send(FrameType::Goodbye, channel, 0, Value::Null)
        .await;
    daemon.send(FrameType::Ping, 0, corr, Value::Null).await;
    daemon.reply(0, corr).await;
}

/// Close route `channel`, then the connection. Its request 10 may not be
/// answered again.
async fn assert_no_further_answer(mut daemon: Daemon, channel: u16) {
    daemon
        .send(FrameType::Goodbye, channel, 0, Value::Null)
        .await;
    daemon.send(FrameType::Goodbye, 0, 0, Value::Null).await;
    while let Some(frame) =
        tokio::time::timeout(Duration::from_secs(30), read_frame(&mut daemon.socket))
            .await
            .expect("connection closes")
            .unwrap_or(None)
    {
        assert_ne!(
            (frame.header.channel, frame.header.corr),
            (channel, 10),
            "one request got a second answer: {}",
            String::from_utf8_lossy(&frame.body)
        );
    }
    daemon.join();
}

fn code(frame: &Frame) -> Value {
    serde_json::from_slice::<Value>(&frame.body).unwrap()["code"].clone()
}

async fn refuse_recorded_call_after_head_closes(cancelled: bool) {
    let (_dir, root) = test_support::test_root("recorded-call-head-closes");
    let ctx = test_support::test_ctx();
    let (mut daemon, handoff) =
        codemode_fixture(&root, &ctx, &[], (head_scope(), run_scope())).await;
    daemon
        .send(FrameType::Request, 9, 10, program_read("head"))
        .await;
    wait_admitted(&handoff).await;
    if cancelled {
        daemon.send(FrameType::Cancel, 9, 10, Value::Null).await;
    }
    close_route(&mut daemon, 1, 1000).await;
    handoff.release.notify_one();
    let answer = daemon.reply(9, 10).await;
    let expected = if cancelled {
        "cancelled"
    } else {
        "run_owner_not_bound"
    };
    assert_eq!(code(&answer), expected);
    assert_no_further_answer(daemon, PROGRAM).await;
}

#[tokio::test]
async fn recorded_program_call_is_refused_once_when_its_head_closes() {
    refuse_recorded_call_after_head_closes(false).await;
}

#[tokio::test]
async fn recorded_program_call_cancelled_before_its_refusal_is_only_cancelled() {
    refuse_recorded_call_after_head_closes(true).await;
}

#[tokio::test]
async fn recorded_program_call_is_refused_once_when_its_run_ends() {
    let (_dir, root) = test_support::test_root("recorded-call-run-ends");
    let ctx = test_support::test_ctx();
    let scopes = [head_scope(), run_scope()];
    let (mut daemon, handoff) = codemode_fixture(
        &root,
        &ctx,
        &["scope.describe"],
        (head_scope(), run_scope()),
    )
    .await;
    // Closing a second route of the run makes AFT ask whether the run ended.
    bind_run(&mut daemon, root.as_path(), 11, run_scope()).await;
    daemon
        .send(FrameType::Request, 9, 10, program_read("head"))
        .await;
    wait_admitted(&handoff).await;
    daemon.send(FrameType::Goodbye, 11, 0, Value::Null).await;
    // A call without a key is refused as soon as the frame loop knows.
    let mut corr = 100;
    loop {
        let probe = json!({"name":"read", "preset":"head", "arguments":{"path":"README.md"}});
        daemon.send(FrameType::Request, 9, corr, probe).await;
        let answer = reply_describing(&mut daemon, (9, corr), &scopes, "run-scope").await;
        if code(&answer) == "run_scope_revoked" {
            break;
        }
        assert!(corr < 500, "the run's end was never noticed");
        corr += 1;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handoff.release.notify_one();
    let answer = reply_describing(&mut daemon, (9, 10), &scopes, "run-scope").await;
    assert_eq!(code(&answer), "run_scope_revoked");
    assert_no_further_answer(daemon, PROGRAM).await;
}

async fn drain(daemon: &mut Daemon) {
    let deadline_ms = crate::db::call_ledger::now_ms() + 30_000;
    let draining = json!({"op":"module.draining", "reason":"restart", "deadline_ms":deadline_ms});
    daemon.send(FrameType::Push, 0, 0, draining).await;
}

/// The state and outcome of the only call recorded in `ctx`'s ledger.
fn recorded(ctx: &AppContext) -> Option<(String, Option<String>)> {
    use rusqlite::OptionalExtension as _;
    let conn = rusqlite::Connection::open(ctx.storage_dir().join("aft.db")).unwrap();
    conn.query_row("SELECT state,outcome FROM call_ledger", [], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .optional()
    .unwrap()
}

/// Another process's write lock on the ledger database. AFT's own connection
/// gives up on it at once, instead of after SQLite's usual five seconds.
fn block_ledger_writes(ctx: &AppContext) -> rusqlite::Connection {
    let db = ctx.db().unwrap();
    db.lock().unwrap().busy_timeout(Duration::ZERO).unwrap();
    let other = rusqlite::Connection::open(ctx.storage_dir().join("aft.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    other
}

#[derive(Clone, Copy, PartialEq)]
enum DrainCase {
    Plain,
    Cancelled,
    /// Another process holds the ledger for half a second.
    BrieflyBusy,
    /// Another process holds the ledger until the caller has its answer.
    Busy,
}

/// Drain AFT while a call is recorded but not started, restart it, and send
/// the call again under the same key, as the session runner does. Returns the
/// two answers.
async fn drain_and_resend(case: DrainCase) -> (Frame, Frame) {
    let (_dir, root) = test_support::test_root("recorded-call-drain");
    let ctx = test_support::test_ctx();
    let (mut daemon, handoff) = stop_ledger_fixture(&root, &ctx, false).await;
    let call = json!({"name":"read", "arguments":{"path":"README.md"}, "call_key":"drained-read"});
    daemon.send(FrameType::Request, 1, 10, call.clone()).await;
    wait_admitted(&handoff).await;
    if case == DrainCase::Cancelled {
        daemon.send(FrameType::Cancel, 1, 10, Value::Null).await;
    }
    let mut writer =
        matches!(case, DrainCase::BrieflyBusy | DrainCase::Busy).then(|| block_ledger_writes(&ctx));
    drain(&mut daemon).await;
    if case == DrainCase::BrieflyBusy {
        tokio::time::sleep(Duration::from_millis(500)).await;
        writer = None;
    }
    let drained = daemon.reply(1, 10).await;
    drop(writer);
    match case {
        // The runner may resend at once, so the key must be free by now.
        DrainCase::Plain | DrainCase::BrieflyBusy => assert_eq!(
            recorded(&ctx),
            None,
            "the caller was told to retry before its key was free"
        ),
        DrainCase::Cancelled | DrainCase::Busy => {
            let settled = tokio::time::timeout(Duration::from_secs(20), async {
                while recorded(&ctx).is_some_and(|(state, _)| state != "Settled") {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            settled.await.expect("the call is settled as not started");
        }
    }
    handoff.release.notify_one();
    daemon.finish().await;

    let mut restarted = Daemon::start(root.as_path(), &ctx, &[], served_dispatch).await;
    restarted
        .bind_session(root.as_path(), 1, true, "ledger-owner")
        .await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    restarted.send(FrameType::Request, 1, 30, call).await;
    let resent = restarted.reply(1, 30).await;
    restarted.finish().await;
    (drained, resent)
}

async fn drained_call_runs_when_resent(case: DrainCase) {
    let (drained, resent) = drain_and_resend(case).await;
    let drained: Value = serde_json::from_slice(&drained.body).unwrap();
    assert_eq!(drained["code"], "module_reloading", "{drained}");
    assert_eq!(drained["detail"]["retryable"], true);
    let resent = String::from_utf8_lossy(&resent.body).into_owned();
    assert!(resent.contains("served"), "the retry was refused: {resent}");
}

#[tokio::test]
async fn call_drained_before_it_started_runs_when_resent_under_its_key() {
    drained_call_runs_when_resent(DrainCase::Plain).await;
}

#[tokio::test]
async fn call_drained_while_the_ledger_is_briefly_busy_still_runs_when_resent() {
    drained_call_runs_when_resent(DrainCase::BrieflyBusy).await;
}

#[tokio::test]
async fn call_whose_key_a_drain_cannot_free_is_answered_as_not_started() {
    let (drained, resent) = drain_and_resend(DrainCase::Busy).await;
    let drained: Value = serde_json::from_slice(&drained.body).unwrap();
    assert_eq!(drained["code"], "not_started", "{drained}");
    assert_eq!(drained["detail"]["call_key"], "drained-read");
    let resent: Value = serde_json::from_slice(&resent.body).unwrap();
    assert_eq!(resent, drained, "the resend repeats the same true answer");
}

#[tokio::test]
async fn call_cancelled_before_a_drain_never_runs_when_resent() {
    let (drained, resent) = drain_and_resend(DrainCase::Cancelled).await;
    assert_eq!(code(&drained), "cancelled");
    let resent: Value = serde_json::from_slice(&resent.body).unwrap();
    assert_eq!(resent["code"], "not_started");
    assert_eq!(resent["detail"]["reason"], "cancelled");
}

/// A caller with reply custody reads late results after its route closes. It
/// can't be told to retry, so its drained call must stay in the ledger.
#[tokio::test]
async fn drained_call_of_a_closed_custody_route_is_settled_for_its_late_reader() {
    let (_dir, root) = test_support::test_root("recorded-call-custody-drain");
    let ctx = test_support::test_ctx();
    let (mut daemon, handoff) = gated_daemon(&root, &ctx, &[]).await;
    let declares = Declares {
        scope: Some(head_scope()),
        capabilities: &["reply_custody"],
        ..Declares::default()
    };
    let (path, principal) = (root.as_path(), Principal::Direct);
    bind_route(&mut daemon, path, 1, "custody-session", principal, declares).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    daemon
        .send(FrameType::Request, 1, 10, program_read("head"))
        .await;
    wait_admitted(&handoff).await;
    close_route(&mut daemon, 1, 1000).await;
    drain(&mut daemon).await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while recorded(&ctx) != Some(("Settled".into(), Some("not_started".into()))) {
            assert_ne!(recorded(&ctx), None, "the late reader lost its answer");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the call is settled as not started");
    handoff.release.notify_one();
    daemon.finish().await;
}

/// The session was stopped while its call waited for its step, and the drain
/// begins before the stop is recorded. The stop's answer must stand.
#[tokio::test]
async fn drain_does_not_offer_a_retry_to_a_call_stopped_in_its_step() {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};
    let (_dir, root) = test_support::test_root("stopped-step-drain");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], served_dispatch).await;
    daemon
        .bind_session(root.as_path(), 1, true, "ledger-owner")
        .await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let call = step_body(
        json!({"name":"read", "arguments":{"path":"README.md"}, "call_key":"stepped-read"}),
        &CallStep::new("msg", 1, vec![0], vec![]),
    )
    .unwrap();
    // Hold the ledger lane, so the stop's record is still queued when the
    // drain begins.
    let release = hold_lane(&daemon.executor, &root, Lane::CallLedger).await;
    daemon.send(FrameType::Request, 1, 10, call.clone()).await;
    daemon
        .send(FrameType::Request, 1, 22, stop_request("stop-step"))
        .await;
    drain(&mut daemon).await;
    daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
    daemon.reply(0, 1000).await;
    release.send(()).unwrap();
    let answer = daemon.reply(1, 10).await;
    assert_eq!(code(&answer), "not_started");
    assert_no_further_answer(daemon, 1).await;

    let mut restarted = Daemon::start(root.as_path(), &ctx, &[], served_dispatch).await;
    restarted
        .bind_session(root.as_path(), 1, true, "ledger-owner")
        .await;
    restarted.send(FrameType::Request, 1, 30, call).await;
    let resent = restarted.reply(1, 30).await;
    assert_eq!(code(&resent), "not_started", "a stopped call ran later");
    restarted.finish().await;
}

/// Binds a route whose shell calls need the person's approval: AFT trusts only
/// the modules it knows.
#[cfg(unix)]
async fn untrusted_daemon(root: &ProjectRootId, ctx: &Arc<AppContext>) -> Daemon {
    let mut daemon = Daemon::start(root.as_path(), ctx, &[], dispatch).await;
    let declares = Declares {
        capabilities: &["elicitation"],
        ..Declares::default()
    };
    let principal = Principal::Reserved {
        module_id: "unknown-module".into(),
    };
    let path = root.as_path();
    bind_route(&mut daemon, path, 1, "untrusted", principal, declares).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    daemon
}

/// Wait until AFT asks the person about the shell call `corr`.
#[cfg(unix)]
async fn wait_asked(daemon: &mut Daemon, corr: u64) {
    loop {
        let frame = daemon.recv().await;
        if frame.header.channel != 1 {
            continue;
        }
        if frame.header.ty == FrameType::Request {
            return;
        }
        assert_ne!(
            frame.header.corr,
            corr,
            "answered without asking: {}",
            String::from_utf8_lossy(&frame.body)
        );
    }
}

/// A shell call that needs approval is recorded before AFT asks. With `asked`
/// the drain closes an open question; otherwise the call arrives after the
/// drain began. Neither command ran.
#[cfg(unix)]
async fn unapproved_shell_can_be_resent_after_a_drain(asked: bool) {
    let (_dir, root) = test_support::test_root("unapproved-shell-drain");
    let ctx = test_support::test_ctx();
    let shell = json!({"name":"bash", "preset":"head", "call_key":"unapproved-shell", "arguments":{
        "command":"true", "description":"Run nothing"
    }});
    let mut daemon = untrusted_daemon(&root, &ctx).await;
    if !asked {
        drain(&mut daemon).await;
    }
    daemon.send(FrameType::Request, 1, 10, shell.clone()).await;
    if asked {
        wait_asked(&mut daemon, 10).await;
        drain(&mut daemon).await;
    }
    let refused = daemon.reply(1, 10).await;
    let refused = String::from_utf8_lossy(&refused.body).into_owned();
    assert!(
        refused.contains("AFT is restarting; retry the call"),
        "{refused}"
    );
    assert_eq!(recorded(&ctx), None, "the retry would get the same refusal");
    daemon.finish().await;

    let mut restarted = untrusted_daemon(&root, &ctx).await;
    restarted.send(FrameType::Request, 1, 30, shell).await;
    wait_asked(&mut restarted, 30).await;
    restarted.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn shell_refused_after_a_drain_began_is_asked_about_when_resent() {
    unapproved_shell_can_be_resent_after_a_drain(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shell_whose_question_a_drain_closed_is_asked_about_when_resent() {
    unapproved_shell_can_be_resent_after_a_drain(true).await;
}

/// Waits for one reply and keeps the frames that arrive before it. A stop's
/// reply and the reply of the call it ends are sent by separate tasks, so
/// either can come before the answer to a later ping.
async fn reply_keeping(
    daemon: &mut Daemon,
    unread: &mut std::collections::VecDeque<Frame>,
    wanted: (u16, u64),
) -> Frame {
    let is_wanted = |frame: &Frame| (frame.header.channel, frame.header.corr) == wanted;
    if let Some(index) = unread.iter().position(is_wanted) {
        return unread.remove(index).unwrap();
    }
    loop {
        let frame = daemon.recv().await;
        if is_wanted(&frame) {
            return frame;
        }
        unread.push_back(frame);
    }
}

async fn recorded_call_around_policy_save(channel: u16, change: PolicyWait) {
    let (_dir, root) = test_support::test_root("recorded-call-policy-saved");
    let ctx = test_support::test_ctx();
    let scopes = (worker_scope(), worker_run_scope());
    let (mut daemon, handoff) = codemode_fixture(&root, &ctx, &[], scopes).await;
    daemon
        .send(FrameType::Request, channel, 10, program_read("worker"))
        .await;
    wait_admitted(&handoff).await;
    // Every worker catalog fetch on this root does this before it saves its
    // settings, so another worker's fetch is enough to trigger it.
    ctx.invalidate_saved_policy_reads();
    let mut unread = std::collections::VecDeque::new();
    let expected = match change {
        PolicyWait::Runs => {
            handoff.release.notify_one();
            "served"
        }
        PolicyWait::Cancelled
        | PolicyWait::Stopped
        | PolicyWait::StoppedAnswerFirst
        | PolicyWait::Drained => {
            // Hold the database so the call stays in its new policy read.
            let db = ctx.db().unwrap();
            let (locked, ready) = oneshot::channel();
            let (unlock, held) = std::sync::mpsc::channel::<()>();
            let holder = std::thread::spawn(move || {
                let _conn = db.lock().unwrap();
                locked.send(()).unwrap();
                let _ = held.recv_timeout(Duration::from_secs(60));
            });
            ready.await.unwrap();
            handoff.release.notify_one();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let expected = match change {
                PolicyWait::Cancelled => {
                    daemon
                        .send(FrameType::Cancel, channel, 10, Value::Null)
                        .await;
                    "\"cancelled\""
                }
                PolicyWait::Stopped | PolicyWait::StoppedAnswerFirst => {
                    let stop = stop_request("stop-program");
                    daemon.send(FrameType::Request, 1, 22, stop).await;
                    if matches!(change, PolicyWait::StoppedAnswerFirst) {
                        // The ping is not sent yet, so this answer precedes
                        // the pong. Put it back as the frame read next.
                        let answer = reply_keeping(&mut daemon, &mut unread, (channel, 10)).await;
                        unread.push_front(answer);
                    }
                    "\"cancelled\""
                }
                _ => {
                    drain(&mut daemon).await;
                    "module_reloading"
                }
            };
            daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
            reply_keeping(&mut daemon, &mut unread, (0, 1000)).await;
            unlock.send(()).unwrap();
            holder.join().unwrap();
            expected
        }
    };
    let answer = tokio::time::timeout(
        Duration::from_secs(20),
        reply_keeping(&mut daemon, &mut unread, (channel, 10)),
    )
    .await
    .expect("the call must not wait for its own ledger row");
    let answer = String::from_utf8_lossy(&answer.body).into_owned();
    assert!(answer.contains(expected), "{answer}");
    assert!(
        unread
            .iter()
            .all(|frame| (frame.header.channel, frame.header.corr) != (channel, 10)),
        "one request got a second answer"
    );
    if matches!(change, PolicyWait::Drained) {
        assert_eq!(recorded(&ctx), None, "the retry must find its key free");
    }
    assert_no_further_answer(daemon, channel).await;
}

/// What happens to a recorded call that has to read its worker's policy again.
#[derive(Clone, Copy)]
enum PolicyWait {
    Runs,
    Cancelled,
    Stopped,
    /// As `Stopped`, and the call's answer arrives before the ping is sent.
    StoppedAnswerFirst,
    Drained,
}

#[tokio::test]
async fn recorded_program_call_runs_when_a_policy_is_saved_meanwhile() {
    recorded_call_around_policy_save(PROGRAM, PolicyWait::Runs).await;
}

#[tokio::test]
async fn cancel_reaches_a_recorded_program_call_waiting_for_its_policy() {
    recorded_call_around_policy_save(PROGRAM, PolicyWait::Cancelled).await;
}

#[tokio::test]
async fn stop_reaches_a_recorded_program_call_waiting_for_its_policy() {
    recorded_call_around_policy_save(PROGRAM, PolicyWait::Stopped).await;
}

#[tokio::test]
async fn drain_answers_a_recorded_program_call_waiting_for_its_policy_once() {
    recorded_call_around_policy_save(PROGRAM, PolicyWait::Drained).await;
}

/// A worker's own call repeats only its confinement read, which is a different
/// wait from the program's policy read above.
#[tokio::test]
async fn recorded_worker_call_runs_when_a_policy_is_saved_meanwhile() {
    recorded_call_around_policy_save(WORKER, PolicyWait::Runs).await;
}

#[tokio::test]
async fn stop_reaches_a_recorded_worker_call_waiting_for_its_policy() {
    recorded_call_around_policy_save(WORKER, PolicyWait::Stopped).await;
}

#[tokio::test]
async fn a_stopped_worker_calls_answer_counts_when_it_arrives_before_the_pong() {
    recorded_call_around_policy_save(WORKER, PolicyWait::StoppedAnswerFirst).await;
}

#[tokio::test]
async fn drain_answers_a_recorded_worker_call_waiting_for_its_policy_once() {
    recorded_call_around_policy_save(WORKER, PolicyWait::Drained).await;
}

/// The head's route closes while the call is recorded, but the head's scope is
/// still live, so the call runs with the access AFT saved for that head.
#[tokio::test]
async fn recorded_program_call_runs_with_its_saved_head_when_the_head_route_closes() {
    let (_dir, root) = test_support::test_root("recorded-call-saved-head");
    let ctx = test_support::test_ctx();
    let scopes = [head_scope(), run_scope()];
    let bound = (head_scope(), run_scope());
    let (mut daemon, handoff) = codemode_fixture(&root, &ctx, &["scope.describe"], bound).await;
    daemon
        .send(FrameType::Request, 9, 10, program_read("head"))
        .await;
    wait_admitted(&handoff).await;
    close_route(&mut daemon, 1, 1000).await;
    handoff.release.notify_one();
    let answer = tokio::time::timeout(
        Duration::from_secs(20),
        reply_describing(&mut daemon, (9, 10), &scopes, ""),
    )
    .await
    .expect("the call must not wait for its own ledger row");
    let answer = String::from_utf8_lossy(&answer.body).into_owned();
    assert!(answer.contains("served"), "{answer}");
    assert_no_further_answer(daemon, PROGRAM).await;
}
