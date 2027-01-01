//! Shell calls and watches whose route can close while they wait, on the real
//! frame loop. A runner restart hands calls back before closing their routes.

use super::*;
use crate::commands::bash_watch::restart::watch_is_held;
use crate::db::call_ledger::{self as ledger, RecordedFrame, Row, State};

const SESSION: &str = "restarting-runner";
const LIMIT: Duration = Duration::from_secs(30);
const WATCH: u64 = 10;

fn head_scope() -> Value {
    json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal"},
        "ref": "head", "scope_epoch": 1, "kind": "head",
        "owner_authorized": true,
    })
}

async fn until(what: &str, mut reached: impl FnMut() -> bool) {
    tokio::time::timeout(LIMIT, async {
        while !reached() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

/// How the watched command or the watch itself ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    TaskExit,
    PatternMatch,
    WatchLimit,
}

struct Watching {
    dir: tempfile::TempDir,
    root: ProjectRootId,
    ctx: Arc<AppContext>,
    daemon: Daemon,
    task: String,
    call: Value,
    key: ledger::Key,
    next_corr: u64,
}

impl Watching {
    /// A watch on route 1 whose command waits for [`Self::let_task`].
    async fn start(name: &str, end: End) -> Self {
        let mut this = Self::prepare(name, end).await;
        this.send_watch().await;
        this
    }

    async fn bound(name: &str) -> Self {
        let (dir, root) = test_support::test_root(name);
        let ctx = test_support::test_ctx();
        let daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
        let mut this = Self {
            dir,
            root,
            ctx,
            daemon,
            task: String::new(),
            call: Value::Null,
            key: ledger::Key {
                carrier: "direct".into(),
                call_key: "watch-across-a-restart".into(),
            },
            next_corr: 1000,
        };
        this.bind(1).await;
        this.ctx
            .wait_for_database_settled(Instant::now() + LIMIT)
            .await;
        this.ctx.update_config(|config| {
            config.experimental_bash_background = true;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.sandbox.profile.worker = crate::config::SandboxMode::Off;
        });
        this
    }

    /// The bound route and the running command, before the watch is sent.
    async fn prepare(name: &str, end: End) -> Self {
        let mut this = Self::bound(name).await;
        this.launch();
        let (timeout, pattern) = match end {
            End::TaskExit => (60_000, None),
            End::PatternMatch => (60_000, Some("ready-marker")),
            End::WatchLimit => (4_000, None),
        };
        let mut arguments = json!({"taskId": this.task, "timeoutMs": timeout});
        if let Some(pattern) = pattern {
            arguments["pattern"] = json!(pattern);
        }
        this.call = json!({
            "name": "bash_watch", "preset": "head",
            "call_key": this.key.call_key, "arguments": arguments,
        });
        this
    }

    async fn send_watch(&mut self) {
        self.daemon
            .send(FrameType::Request, 1, WATCH, self.call.clone())
            .await;
        let watches = self.daemon.metrics.clone();
        until("the watch starts", || {
            watches
                .watch_yields
                .waiting(route_key(1, 1), WATCH)
                .is_some()
        })
        .await;
    }

    async fn bind(&mut self, channel: u16) {
        let corr = u64::from(channel) + 100;
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            identity: subc_protocol::BindIdentity::new("runner", SESSION),
            principal: Some(Principal::Direct),
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope: Some(serde_json::from_value(head_scope()).unwrap()),
            role_versions: Some(std::collections::BTreeMap::from([(
                "tool-provider".into(),
                "v1".into(),
            )])),
            call_mode: None,
        })
        .unwrap();
        crate::subc::stamp_bind_workdir_for_test(&mut bind, self.root.as_path());
        bind["consumer_capabilities"] = json!(["tool-result/v1", "held-reply/v1", "call-yield/v1"]);
        self.daemon.send(FrameType::Request, 0, corr, bind).await;
        let ack = self.daemon.reply(0, corr).await;
        assert!(
            matches!(
                serde_json::from_slice(&ack.body),
                Ok(ModuleControlResponse::RouteBindAck {})
            ),
            "bind refused: {}",
            String::from_utf8_lossy(&ack.body)
        );
    }

    /// Starts a command that prints a marker once `print` exists and ends once
    /// `exit` does.
    fn launch(&mut self) {
        let gate = |name: &str| {
            let file = self.dir.path().join(name);
            crate::test_gate::gate(&format!("'{}'", file.display()), "sleep 0.02")
        };
        let command = format!(
            "{}; echo ready-marker; {}; echo task-released",
            gate("print"),
            gate("exit")
        );
        let request = serde_json::from_value(json!({
            "id": "launch", "command": "bash", "session_id": SESSION,
            "params": {"command": command, "background": true, "timeout": 120_000},
        }))
        .unwrap();
        let principal = AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 1,
            route_epoch: 1,
            project_root: self.root.as_path().into(),
            harness: "runner".into(),
            session_id: SESSION.into(),
            principal_id: Some("direct".into()),
        };
        let launched = crate::sandbox_spawn::with_authenticated_principal(principal, || {
            crate::commands::bash::handle(&request, &self.ctx)
        });
        assert!(launched.success, "{launched:?}");
        self.task = launched.data["task_id"].as_str().unwrap().to_owned();
    }

    fn let_task(&self, step: &str) {
        std::fs::write(self.dir.path().join(step), "").unwrap();
    }

    fn reach(&self, end: End) {
        match end {
            End::TaskExit => {
                self.let_task("print");
                self.let_task("exit");
            }
            End::PatternMatch => self.let_task("print"),
            End::WatchLimit => {}
        }
    }

    fn task_runs(&self) -> bool {
        self.ctx
            .bash_background()
            .observed_status(&self.task, SESSION, 0)
            .is_some_and(|task| !task.info.status.is_terminal())
    }

    fn row(&self) -> Row {
        let db = self.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        ledger::get(&conn, &self.key).unwrap().unwrap()
    }

    fn assert_unsettled(&self) {
        let row = self.row();
        assert_eq!(row.state, State::DispatchStarted, "{row:?}");
    }

    async fn settled(&self) -> RecordedFrame {
        until("the call settles", || self.row().state == State::Settled).await;
        self.row().frame.unwrap()
    }

    async fn send_yield(&mut self, reason: &str) -> u64 {
        self.next_corr += 1;
        let request = json!({
            "name": "tool.yield",
            "arguments": {"call_key": self.key.call_key, "reason": reason},
        });
        self.daemon
            .send(FrameType::Request, 1, self.next_corr, request)
            .await;
        self.next_corr
    }

    /// Yields until the watch waits. Returns its reply on route 1.
    async fn hand_back(&mut self, reason: &str) -> Value {
        loop {
            let corr = self.send_yield(reason).await;
            let (mut answer, mut reply) = (None::<Value>, None);
            loop {
                let frame = self.daemon.recv().await;
                let body = || serde_json::from_slice(&frame.body).unwrap();
                match (frame.header.channel, frame.header.corr) {
                    (1, WATCH) => reply = Some(body()),
                    (1, other) if other == corr => answer = Some(body()),
                    _ => {}
                }
                match (&answer, &reply) {
                    (Some(answer), Some(_)) if answer["answer"] == "accepted" => {
                        return reply.unwrap();
                    }
                    (Some(answer), None) if answer["answer"] != "accepted" => {
                        assert_eq!(answer["reason"], "not_waiting", "{answer}");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    async fn restart_hold(&mut self) {
        let held = self.hand_back("runner_restart").await;
        assert_eq!(held["held"], json!({"reason":"running", "yielded":true}));
        self.assert_unsettled();
    }

    /// Closes route 1 and waits until the frame loop has done it. Returns the
    /// frames it sent for the watch.
    async fn close_route(&mut self) -> Vec<Value> {
        self.daemon
            .send(FrameType::Goodbye, 1, 0, Value::Null)
            .await;
        self.next_corr += 1;
        let ping = self.next_corr;
        self.daemon
            .send(FrameType::Ping, 0, ping, Value::Null)
            .await;
        let mut replies = Vec::new();
        loop {
            let frame = self.daemon.recv().await;
            if (frame.header.channel, frame.header.corr) == (1, WATCH) {
                replies.push(serde_json::from_slice(&frame.body).unwrap());
            } else if frame.header.ty == FrameType::Pong && frame.header.corr == ping {
                return replies;
            }
        }
    }

    /// The recorded result without the parts that differ between two runs of
    /// the same scenario: task and process ids, folders and elapsed times.
    fn normalized(&self, frame: &RecordedFrame) -> String {
        let body = String::from_utf8(frame.body.clone()).unwrap();
        let body = body.replace(&self.task, "TASK");
        let body = body.replace(self.root.as_path().to_str().unwrap(), "ROOT");
        // macOS reaches its temporary folder through a link, so the command can
        // name the same folder without the resolved prefix.
        let body = body.replace(self.dir.path().to_str().unwrap(), "ROOT");
        // Any reply can come between the end of a task and the first check for
        // processes it left behind.
        let body = body.replace(
            r#""live_descendants":null,"live_descendants_unavailable":"not_checked""#,
            r#""live_descendants":[]"#,
        );
        let varying = [
            r#""(started_at|duration_ms|elapsed_ms|child_pid)":\d+"#,
            r"(Waited|after) \d+ms",
            r"\) \d+s\\n",
            r"at \d{4}-[0-9:. -]+Z",
            r"about \d+ (minutes?|seconds?) remain",
            r"aft-test-context-[A-Za-z0-9]+",
        ]
        .join("|");
        let varying = regex::Regex::new(&varying).unwrap();
        format!("{:?} {}", frame.ty, varying.replace_all(&body, "_"))
    }

    async fn finish(self) {
        self.let_task("print");
        self.let_task("exit");
        self.daemon.finish().await;
    }
}

/// Names the first difference, since the results are long.
fn assert_same_result(left: &str, right: &str) {
    let same = left
        .char_indices()
        .zip(right.chars())
        .find(|((_, left), right)| left != right)
        .map_or(left.len().min(right.len()), |((at, _), _)| at);
    let excerpt = |text: &str| text[..text.ceil_char_boundary(same + 80)].to_owned();
    assert!(
        left == right,
        "the results differ at byte {same}:\n{}\n{}",
        &excerpt(left)[left.floor_char_boundary(same.saturating_sub(80))..],
        &excerpt(right)[right.floor_char_boundary(same.saturating_sub(80))..],
    );
}

/// The result the ledger keeps for the same watch when nothing interrupts it.
async fn ordinary_result(end: End) -> String {
    let watching = Watching::start("watch-ordinary-result", end).await;
    watching.reach(end);
    let settled = watching.settled().await;
    let normalized = watching.normalized(&settled);
    watching.finish().await;
    normalized
}

async fn held_watch_outlives_its_route(end: End, second_route: bool) {
    let mut watching = Watching::start("watch-outlives-route", end).await;
    watching.restart_hold().await;
    assert_eq!(watching.close_route().await, Vec::<Value>::new());
    watching.assert_unsettled();
    if second_route {
        watching.bind(2).await;
        let call = watching.call.clone();
        watching.daemon.send(FrameType::Request, 2, 20, call).await;
    }
    watching.reach(end);
    let settled = watching.settled().await;
    let body = String::from_utf8(settled.body.clone()).unwrap();
    let expected = match end {
        End::TaskExit => "task-released",
        End::PatternMatch => "matched \\\"ready-marker\\\"",
        End::WatchLimit => "Still running after",
    };
    assert!(body.contains(expected), "{body}");
    if second_route {
        // The runner that came back sends the call again and gets that result.
        let reply = watching.daemon.reply(2, 20).await;
        assert_eq!(reply.header.ty, settled.ty);
        assert_eq!(String::from_utf8(reply.body).unwrap(), body);
    }
    let normalized = watching.normalized(&settled);
    watching.finish().await;
    assert_same_result(&normalized, &ordinary_result(end).await);
}

#[tokio::test]
async fn held_watch_whose_route_closed_settles_when_its_task_ends() {
    held_watch_outlives_its_route(End::TaskExit, false).await;
}

#[tokio::test]
async fn held_watch_whose_route_closed_settles_when_its_pattern_matches() {
    held_watch_outlives_its_route(End::PatternMatch, false).await;
}

#[tokio::test]
async fn held_watch_whose_route_closed_settles_at_its_own_limit() {
    held_watch_outlives_its_route(End::WatchLimit, false).await;
}

#[tokio::test]
async fn held_watch_whose_route_closed_answers_a_second_route_of_its_session() {
    held_watch_outlives_its_route(End::TaskExit, true).await;
}

#[tokio::test]
async fn stop_after_the_route_closed_ends_a_held_watch_and_its_task() {
    let mut watching = Watching::start("watch-stop-after-close", End::TaskExit).await;
    watching.restart_hold().await;
    watching.close_route().await;
    watching.bind(2).await;
    watching
        .daemon
        .send(FrameType::Request, 2, 21, stop_request("after-close"))
        .await;
    let settled = watching.settled().await;
    let body: Value = serde_json::from_slice(&settled.body).unwrap();
    // A Stop also ends the chat's own commands, and that can come first.
    let status = body["structuredContent"]["status"].as_str();
    assert!(
        matches!(status, Some("running" | "killing" | "killed")),
        "{body}"
    );
    until("the Stop ends the command", || !watching.task_runs()).await;
    watching.finish().await;
}

/// The runner reads this result for a call it never got a reply to, so it must
/// read like the reply of a watch handed back for a person's message.
#[tokio::test]
async fn unheld_watch_whose_route_closed_ends_as_if_handed_back_for_a_message() {
    let mut watching = Watching::start("watch-unheld-close", End::TaskExit).await;
    watching.close_route().await;
    let settled = watching.settled().await;
    assert!(watching.task_runs());
    let closed = watching.normalized(&settled);
    assert!(closed.contains("Still running _ of waiting"), "{closed}");
    watching.finish().await;

    let mut watching = Watching::start("watch-message-handback", End::TaskExit).await;
    watching.hand_back("person_message").await;
    let settled = watching.settled().await;
    let handed_back = watching.normalized(&settled);
    watching.finish().await;
    assert_same_result(&closed, &handed_back);
}

/// The watch is still queued behind another job when its route closes.
#[tokio::test]
async fn watch_that_starts_after_its_route_closed_ends_with_an_answer() {
    let mut watching = Watching::prepare("watch-queued-close", End::TaskExit).await;
    let release = hold_lane(&watching.daemon.executor, &watching.root, Lane::Mutating).await;
    watching.send_watch().await;
    assert_eq!(watching.close_route().await, Vec::<Value>::new());
    watching.assert_unsettled();
    release.send(()).unwrap();
    let settled = watching.settled().await;
    let body = String::from_utf8(settled.body).unwrap();
    assert!(body.contains("Still running after"), "{body}");
    assert!(watching.task_runs());
    watching.finish().await;
}

/// The held watch can wait for long after the runner has come back. The rest of
/// its step must not wait for it on the new route.
#[tokio::test]
async fn held_watch_whose_route_closed_does_not_hold_back_its_step() {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};
    let mut watching = Watching::prepare("watch-step-after-close", End::TaskExit).await;
    let file = watching.root.as_path().join("file.txt");
    std::fs::write(&file, "before-needle\n").unwrap();
    let step =
        |call, index, after| step_body(call, &CallStep::new("msg", index, after, vec![])).unwrap();
    watching.call = step(watching.call.clone(), 0, vec![]);
    watching.send_watch().await;
    watching.restart_hold().await;
    watching.close_route().await;
    watching.bind(2).await;
    let edit = json!({"name":"edit", "preset":"head", "arguments":{"path":"file.txt","edits":[{"oldString":"before-needle","newString":"after-needle"}]}});
    let edit = step(edit, 1, vec![0]);
    watching.daemon.send(FrameType::Request, 2, 22, edit).await;
    watching
        .daemon
        .send(FrameType::Ping, 0, 500, Value::Null)
        .await;
    // The step order stops waiting after a while, so look right after the frame
    // loop has admitted the edit.
    let (mut reply, mut admitted) = (None, false);
    while !admitted || reply.is_none() {
        let frame = watching.daemon.recv().await;
        if frame.header.ty == FrameType::Pong && frame.header.corr == 500 {
            let order = &watching.daemon.metrics.step_order;
            assert!(!order.is_waiting(route_key(2, 1), 22));
            admitted = true;
        } else if (frame.header.channel, frame.header.corr) == (2, 22) {
            reply = Some(frame);
        }
    }
    let reply = reply.unwrap();
    let body = String::from_utf8_lossy(&reply.body);
    assert_eq!(reply.header.ty, FrameType::Response, "{body}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after-needle\n");
    watching.assert_unsettled();
    watching.finish().await;
}

/// These tests exercise ordering, not the sandbox launcher.
fn plain_launcher(watching: &Watching) -> impl Drop {
    use std::os::unix::fs::PermissionsExt as _;
    let launcher = watching.dir.path().join("launcher");
    std::fs::write(
        &launcher,
        "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test(
        watching.root.as_path(),
        launcher,
    )
}

async fn start_step_writer(watching: &mut Watching) {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};
    let root = watching.root.as_path();
    std::fs::write(root.join("answer.txt"), "before-command\n").unwrap();
    let call = step_body(
        json!({"name":"bash","call_key":watching.key.call_key,"preset":"head","arguments":{
            "command":"touch started; while [ ! -f release ]; do sleep .02; done; echo after-command > answer.txt",
            "timeout":60000,"wait":true}}),
        &CallStep::new("msg", 0, vec![], vec![]),
    )
    .unwrap();
    watching
        .daemon
        .send(FrameType::Request, 1, WATCH, call)
        .await;
    until("the command starts", || root.join("started").exists()).await;
}

async fn send_step_reader(watching: &mut Watching, route: u16, keyed: bool) {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};
    let mut read = json!({"name":"read","preset":"head","arguments":{"path":"answer.txt"}});
    if keyed {
        read["call_key"] = json!("read-after-shell");
    }
    let read = step_body(read, &CallStep::new("msg", 1, vec![0], vec![])).unwrap();
    watching
        .daemon
        .send(FrameType::Request, route, 20, read)
        .await;
    let order = watching.daemon.metrics.step_order.clone();
    until("the read waits for the command", || {
        order.is_waiting(route_key(route, 1), 20)
    })
    .await;
}

async fn reader_after_route_closed(hand_back: bool) {
    let mut watching = Watching::bound("reader-after-shell-route-close").await;
    let _launcher = plain_launcher(&watching);
    start_step_writer(&mut watching).await;
    if hand_back {
        let held = watching.hand_back("runner_restart").await;
        assert_eq!(held["held"]["yielded"], true, "{held}");
    }
    assert!(watching.close_route().await.is_empty());
    watching.bind(2).await;
    send_step_reader(&mut watching, 2, true).await;

    // The read already waits on the replacement route. Only the command's
    // write and exit can release it, not the original route closing.
    std::fs::write(watching.root.as_path().join("release"), "").unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), watching.daemon.reply(2, 20)).await;
    watching.finish().await;
    let reply = reply.expect("the read did not end after the command finished");
    assert_eq!(reply.header.ty, FrameType::Response);
    let body = String::from_utf8_lossy(&reply.body);
    assert!(body.contains("after-command"), "{body}");
    assert!(!body.contains("before-command"), "{body}");
}

#[tokio::test]
async fn step_reader_sees_the_command_write_after_a_runner_restart() {
    reader_after_route_closed(true).await;
}

#[tokio::test]
async fn step_reader_sees_the_command_write_after_an_abrupt_route_close() {
    reader_after_route_closed(false).await;
}

#[tokio::test]
async fn step_reader_waiting_on_purpose_does_not_warn_but_a_slow_read_does() {
    for keyed in [false, true] {
        let mut watching = Watching::bound("step-reader-warning").await;
        let _launcher = plain_launcher(&watching);
        start_step_writer(&mut watching).await;
        send_step_reader(&mut watching, 1, keyed).await;

        // This keyed call is slow for a different reason: ledger admission
        // cannot start until the lane is free. It has no step to wait for.
        let release = hold_lane(&watching.daemon.executor, &watching.root, Lane::CallLedger).await;
        let read = json!({"name":"read","call_key":"slow-read","preset":"head","arguments":{"path":"answer.txt"}});
        watching.daemon.send(FrameType::Request, 1, 21, read).await;
        until("the unrelated read queues for ledger admission", || {
            watching
                .daemon
                .executor
                .queued_lane_for_test(&watching.root, "ledger-1-21")
                == Some(Lane::CallLedger)
        })
        .await;

        let warnings = std::sync::Mutex::new(Vec::new());
        watching
            .daemon
            .metrics
            .warn_unanswered_tools_with(Instant::now() + Duration::from_secs(29), &|line| {
                warnings.lock().unwrap().push(line.to_owned())
            });
        drop(release);
        watching.daemon.reply(1, 21).await;
        std::fs::write(watching.root.as_path().join("release"), "").unwrap();
        watching.daemon.reply(1, 20).await;
        watching.finish().await;
        let warnings = warnings.into_inner().unwrap();
        assert!(
            warnings
                .iter()
                .any(|line| line.contains("name=read") && line.contains("corr=21 ")),
            "{warnings:?}"
        );
        assert!(
            !warnings.iter().any(|line| line.contains("corr=20 ")),
            "keyed={keyed}: {warnings:?}"
        );
    }
}

/// Another process's write lock on aft.db.
struct BlockedWrites {
    _lock: rusqlite::Connection,
}

impl BlockedWrites {
    /// AFT's own writes give up on the lock after `patience`.
    fn new(ctx: &AppContext, patience: Duration) -> Self {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        conn.busy_timeout(patience).unwrap();
        let other = rusqlite::Connection::open(conn.path().unwrap()).unwrap();
        other.busy_timeout(LIMIT).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        Self { _lock: other }
    }
}

/// Yields for a restart while the database is blocked, and closes the route
/// before the hold is saved.
async fn close_before_the_hold_is_saved(name: &str) -> (Watching, BlockedWrites) {
    let mut watching = Watching::start(name, End::TaskExit).await;
    let watches = watching.daemon.metrics.clone();
    let route = route_key(1, 1);
    let signal = watches.watch_yields.waiting(route, WATCH).unwrap();
    // Long enough for the close below to happen during the first attempt.
    let blocked = BlockedWrites::new(&watching.ctx, Duration::from_secs(5));
    loop {
        // Refused at once until the watch waits. Then its hold is reserved
        // while the write waits for the lock.
        let corr = watching.send_yield("runner_restart").await;
        let answer = tokio::time::timeout(Duration::from_secs(1), watching.daemon.reply(1, corr));
        if answer.await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(watch_is_held(&signal));
    watching.close_route().await;
    assert!(
        watches.watch_yields.waiting(route, WATCH).is_some(),
        "the route must close before the hold is saved"
    );
    (watching, blocked)
}

async fn assert_result_after_the_race(watching: Watching) {
    watching.assert_unsettled();
    watching.reach(End::TaskExit);
    let settled = watching.settled().await;
    let normalized = watching.normalized(&settled);
    watching.finish().await;
    assert_same_result(&normalized, &ordinary_result(End::TaskExit).await);
}

#[tokio::test]
async fn hold_saved_after_the_route_closed_keeps_the_watch() {
    let (watching, blocked) = close_before_the_hold_is_saved("watch-late-hold").await;
    drop(blocked);
    let watches = watching.daemon.metrics.clone();
    until("the hold is saved", || {
        watches.watch_yields.held(&watching.key).is_some()
    })
    .await;
    assert_result_after_the_race(watching).await;
}

#[tokio::test]
async fn hold_that_fails_after_the_route_closed_is_saved_later() {
    let (watching, blocked) = close_before_the_hold_is_saved("watch-failed-hold").await;
    // The first attempt gives up after five seconds and must not be the last.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let watches = watching.daemon.metrics.clone();
    assert!(watches.watch_yields.held(&watching.key).is_none());
    drop(blocked);
    until("the hold is saved", || {
        watches.watch_yields.held(&watching.key).is_some()
    })
    .await;
    assert_result_after_the_race(watching).await;
}

#[tokio::test]
async fn hold_that_failed_before_the_route_closed_leaves_an_ordinary_watch() {
    let mut watching = Watching::start("watch-refused-hold", End::TaskExit).await;
    let signal = watching
        .daemon
        .metrics
        .watch_yields
        .waiting(route_key(1, 1), WATCH)
        .unwrap();
    let blocked = BlockedWrites::new(&watching.ctx, Duration::ZERO);
    // Whether the watch waits already or not, the yield is refused. Once it
    // waits, the refusal comes from the failed write.
    until("the watch waits", || {
        crate::commands::bash_watch::restart::reserve_watch_hold(&signal)
    })
    .await;
    assert!(crate::commands::bash_watch::restart::clear_watch_hold(
        &signal
    ));
    let corr = watching.send_yield("runner_restart").await;
    let refused = watching.daemon.reply(1, corr).await;
    let refused: Value = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(
        refused,
        json!({"answer":"not_yieldable", "reason":"not_waiting"})
    );
    assert!(!watch_is_held(&signal));
    drop(blocked);
    watching.close_route().await;
    let settled = watching.settled().await;
    let body = String::from_utf8(settled.body).unwrap();
    assert!(body.contains("Still running after"), "{body}");
    assert!(watching.task_runs());
    watching.finish().await;
}
