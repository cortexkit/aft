use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "held_release/ordering.rs"]
mod ordering;
#[cfg(unix)]
#[path = "held_release/rebound.rs"]
mod rebound;
#[cfg(unix)]
#[path = "held_release/restart.rs"]
mod restart;

const RELEASE_CONSUMER: [&str; 4] = [
    "tool-result/v1",
    "held-reply/v1",
    "call-yield/v1",
    "held-release/v1",
];
const NOTICE_SESSION: &str = "held-release-notice-session";

fn broca() -> Principal {
    Principal::Reserved {
        module_id: "broca".into(),
    }
}

#[test]
fn held_release_after_runner_restart_uses_fresh_route() {
    run_claimed_release_test("held-release-after-restart", |mut input| async move {
        let listener = input.listener.into_std().unwrap();
        input.listener = TcpListener::from_std(listener.try_clone().unwrap()).unwrap();
        let key = input.key.clone();
        let daemon_id = input.daemon_id;
        let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
        let (notices, mut received) = mpsc::unbounded_channel();
        let runner = tokio::spawn(serve_runner_notices(
            TcpListener::from_std(listener).unwrap(),
            key,
            daemon_id,
            notices,
        ));
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(stream, &root, 1, NOTICE_SESSION, broca(), &YIELD_CONSUMER).await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;
        let pid_path = root.join("held-release.pid");
        let release = root.join("held-release.release");
        let key = unique("held-release");
        call(
                stream, 1, 100, "bash", &key,
                json!({"description":"Wait across a runner restart", "command":held_command(&pid_path, &release), "wait":true, "timeout":60000}),
            ).await;
        let pid = read_pid(&pid_path).await;
        yield_reason_until_accepted(stream, &mut inbox, 1, 200, &key, "runner_restart").await;
        let held = answer(
            &inbox
                .reply(stream, 1, 100, Duration::from_secs(5), "restart hold")
                .await,
        );
        assert_eq!(held["held"]["yielded"], true, "{held}");
        let task = held["held"]["detail"]["task_id"]
            .as_str()
            .expect("held task ID");
        bind_head(stream, &root, 2, NOTICE_SESSION, broca(), &RELEASE_CONSUMER).await;
        send_frame(
            stream,
            Frame::build(FrameType::Goodbye, control_flags(), 1, 1, 250, Vec::new()).unwrap(),
        )
        .await;

        let sent = Instant::now();
        send_yield(stream, 2, 300, &key).await;
        let release_answer = answer(
            &inbox
                .reply(stream, 2, 300, Duration::from_secs(5), "held release")
                .await,
        );
        // Let the command exit even when the provider under test refused the release.
        let still_running = alive(pid);
        if release_answer != json!({"answer":"accepted"}) {
            std::fs::write(&release, "").unwrap();
        }
        assert_eq!(release_answer, json!({"answer":"accepted"}));
        let result = late_result(stream, &mut inbox, 2, &key).await;
        assert!(sent.elapsed() < Duration::from_secs(5));
        assert!(result.get("held").is_none(), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Detached because a user message arrived."),
            "{text}"
        );
        assert_eq!(handed_back_task(text), task);
        assert!(
            still_running && alive(pid),
            "release must not stop the command"
        );

        // A held watch gives back its current state, not ownership of the
        // task. Use the urgent reason on a different route from the watch.
        let watch = unique("release-watch");
        call(
            stream,
            2,
            400,
            "bash_watch",
            &watch,
            json!({"taskId":task,"timeoutMs":60000}),
        )
        .await;
        yield_reason_until_accepted(stream, &mut inbox, 2, 500, &watch, "runner_restart").await;
        let held_watch = answer(
            &inbox
                .reply(stream, 2, 400, Duration::from_secs(5), "restart watch hold")
                .await,
        );
        assert_eq!(held_watch["held"]["yielded"], true, "{held_watch}");
        bind_head(stream, &root, 3, NOTICE_SESSION, broca(), &RELEASE_CONSUMER).await;
        send_yield_reason(stream, 3, 600, &watch, URGENT_NOTICE).await;
        let answer = answer(
            &inbox
                .reply(
                    stream,
                    3,
                    600,
                    Duration::from_secs(5),
                    "urgent held watch release",
                )
                .await,
        );
        assert_eq!(answer, json!({"answer":"accepted"}));
        let watch_result = late_result(stream, &mut inbox, 3, &watch).await;
        assert!(watch_result.get("held").is_none(), "{watch_result}");
        let watch_text = watch_result["content"][0]["text"].as_str().unwrap();
        assert!(
            watch_text.contains(&format!("Task {task}: running")),
            "{watch_text}"
        );
        assert!(alive(pid));
        assert!(
            received.try_recv().is_err(),
            "completion before the command exited"
        );
        std::fs::write(&release, "").unwrap();

        let (session, notice) = tokio::time::timeout(Duration::from_secs(15), received.recv())
            .await
            .unwrap_or_else(|_| {
                let metadata = daemon
                    .executor
                    .actor_context(&ProjectRootId::from_path(&root).unwrap())
                    .and_then(|ctx| ctx.bash_background().notice_metadata(task));
                panic!("completion notice timed out; task metadata: {metadata:?}");
            })
            .expect("runner notice channel closed");
        assert_eq!(session, NOTICE_SESSION);
        assert_eq!(notice["params"]["notice"], true, "{notice}");
        assert!(
            notice.to_string().contains(task) && notice.to_string().contains("released"),
            "{notice}"
        );
        let ctx = daemon
            .executor
            .actor_context(&ProjectRootId::from_path(&root).unwrap())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ctx
                .bash_background()
                .notice_metadata(task)
                .is_some_and(|metadata| metadata.completion_delivered)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("runner acknowledgement did not retire the completion notice");
        if let Ok(Some((_, repeated))) =
            tokio::time::timeout(Duration::from_millis(500), received.recv()).await
        {
            panic!("completion notice was repeated: {repeated}");
        }
        assert_eq!(
            late_entries(stream, &mut inbox, 2, 700, &key).await.len(),
            1
        );
        assert_eq!(
            late_entries(stream, &mut inbox, 3, 701, &watch).await.len(),
            1
        );
        assert!(
            !inbox.frames.iter().any(|frame| {
                matches!(frame.header.ty, FrameType::Response | FrameType::Error)
                    && matches!(
                        (frame.header.channel, frame.header.corr),
                        (1, 100) | (2, 400)
                    )
            }),
            "the original held route received a second terminal frame"
        );
        runner.abort();
        send_connection_goodbye(stream).await;
    });
}

#[test]
fn held_release_requires_a_session_notice_address() {
    run_claimed_release_test("held-release-no-session-notice", |input| async move {
        let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(
            stream,
            &root,
            1,
            SESSION,
            Principal::Direct,
            &YIELD_CONSUMER,
        )
        .await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;
        let (key, release, pid) = hold_bash(stream, &mut inbox, &root, "no-notice").await;
        bind_head(
            stream,
            &root,
            2,
            SESSION,
            Principal::Direct,
            &RELEASE_CONSUMER,
        )
        .await;
        send_yield(stream, 2, 300, &key).await;
        let refusal = answer(
            &inbox
                .reply(
                    stream,
                    2,
                    300,
                    Duration::from_secs(5),
                    "unaddressable held release",
                )
                .await,
        );
        assert_eq!(
            refusal,
            json!({"answer":"not_yieldable","reason":"no_session_notice"})
        );
        assert!(late_entries(stream, &mut inbox, 2, 301, &key)
            .await
            .is_empty());
        assert!(alive(pid));
        std::fs::write(&release, "").unwrap();
        let real = late_result(stream, &mut inbox, 2, &key).await;
        assert!(real["content"].to_string().contains("released"), "{real}");
        send_connection_goodbye(stream).await;
    });
}

#[test]
fn held_release_and_completion_have_one_terminal_result() {
    run_claimed_release_test("held-release-completion-race", |input| async move {
        let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(stream, &root, 1, SESSION, broca(), &YIELD_CONSUMER).await;
        bind_head(stream, &root, 2, SESSION, broca(), &RELEASE_CONSUMER).await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;
        for settled_first in [true, false] {
            let name = if settled_first {
                "settled-first"
            } else {
                "release-race"
            };
            let (key, release, _) = hold_bash(stream, &mut inbox, &root, name).await;
            std::fs::write(&release, "").unwrap();
            let before = if settled_first {
                Some(late_result(stream, &mut inbox, 2, &key).await)
            } else {
                None
            };
            send_yield(stream, 2, 300, &key).await;
            let yielded = answer(
                &inbox
                    .reply(stream, 2, 300, Duration::from_secs(5), name)
                    .await,
            );
            let result = late_result(stream, &mut inbox, 2, &key).await;
            if yielded["answer"] == "accepted" {
                assert!(!settled_first, "release replaced a committed result");
                assert!(result["content"]
                    .to_string()
                    .contains("Detached because a user message arrived."));
            } else {
                assert_eq!(yielded, json!({"answer":"unknown_call"}));
                assert!(
                    result["content"].to_string().contains("released"),
                    "{result}"
                );
            }
            if let Some(before) = before {
                assert_eq!(result, before);
            }
            send_yield(stream, 2, 302, &key).await;
            assert_eq!(
                answer(
                    &inbox
                        .reply(stream, 2, 302, Duration::from_secs(5), "repeat release")
                        .await
                ),
                json!({"answer":"unknown_call"})
            );
            let entries = late_entries(stream, &mut inbox, 2, 303, &key).await;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["result"], result);
        }
        send_connection_goodbye(stream).await;
    });
}

fn run_claimed_release_test<F, Fut>(name: &'static str, driver: F)
where
    F: FnOnce(FakeDaemonInput) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    run_subc_bridge_test_inner(
        name,
        Duration::from_secs(90),
        || {
            vec![
                set_test_env("SUBC_MODULE_ID", "aft"),
                set_test_env("SUBC_LAUNCH_NONCE", "test-launch-nonce"),
            ]
        },
        driver,
        |_, _, _| {},
        true,
        None,
        yield_dispatch,
        bridge_executor_config(),
        None,
        None,
        None,
    );
}

async fn hold_bash(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    root: &Path,
    name: &str,
) -> (String, std::path::PathBuf, i32) {
    let key = unique(name);
    let release = root.join(format!("{name}.release"));
    let pid_path = root.join(format!("{name}.pid"));
    call(stream, 1, 100, "bash", &key,
        json!({"description":"Wait across a runner restart", "command":held_command(&pid_path, &release), "wait":true,"timeout":60000}),
    ).await;
    let pid = read_pid(&pid_path).await;
    yield_reason_until_accepted(stream, inbox, 1, 200, &key, "runner_restart").await;
    let held = answer(
        &inbox
            .reply(stream, 1, 100, Duration::from_secs(5), "restart hold")
            .await,
    );
    assert_eq!(held["held"]["yielded"], true, "{held}");
    (key, release, pid)
}

async fn late_entries(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    route: u16,
    corr: u64,
    key: &str,
) -> Vec<Value> {
    request(
        stream,
        route,
        corr,
        json!({"name":"late_results", "arguments":{}}),
    )
    .await;
    let page = answer(
        &inbox
            .reply(
                stream,
                route,
                corr,
                Duration::from_secs(5),
                "late results page",
            )
            .await,
    );
    page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["call_key"] == key)
        .cloned()
        .collect()
}

async fn serve_runner_notices(
    listener: TcpListener,
    key: Vec<u8>,
    daemon_id: [u8; subc_transport::DAEMON_ID_LEN],
    notices: mpsc::UnboundedSender<(String, Value)>,
) {
    while let Ok((mut stream, _)) = listener.accept().await {
        let notices = notices.clone();
        let key = key.clone();
        tokio::spawn(async move {
            if authenticate_server(
                &mut stream,
                &key,
                &daemon_id,
                FAKE_DAEMON_VERSION,
                Duration::from_secs(5),
            )
            .await
            .is_err()
            {
                return;
            }
            let Ok(Some(open)) = crate::subc_fake::read_frame(&mut stream).await else {
                return;
            };
            serve_runner_stream(stream, open, notices, Default::default()).await;
        });
    }
}

/// The epoch under which the fake daemon admits scoped routes to the runner.
#[derive(Default)]
struct RunnerScope {
    /// As the real daemon does, refuse any other epoch with `scope_ended`.
    /// Zero admits every epoch.
    live_epoch: AtomicU64,
    /// When set, the next notice reaches the runner but its reply is lost, and
    /// the scope moves to this epoch before AFT can send again.
    lose_reply_and_move_to: AtomicU64,
    /// The epoch each admitted scoped route named.
    admitted: std::sync::Mutex<Vec<u64>>,
}

impl RunnerScope {
    fn admits(&self, open: &Value) -> bool {
        let Some(epoch) = open["scope"]["scope_epoch"].as_u64() else {
            return true;
        };
        let live = self.live_epoch.load(Ordering::SeqCst);
        if live != 0 && live != epoch {
            return false;
        }
        self.admitted.lock().unwrap().push(epoch);
        true
    }
}

/// Serve one authenticated daemon connection whose first frame is `open`. A
/// `route.open` to Broca becomes a runner that records every notice sent to
/// [`NOTICE_SESSION`]; anything else gets the fake daemon's refusals.
async fn serve_runner_stream(
    mut stream: tokio::net::TcpStream,
    mut open: Frame,
    notices: mpsc::UnboundedSender<(String, Value)>,
    scope: std::sync::Arc<RunnerScope>,
) {
    let mut open_body = body(&open);
    while open_body["op"] == "route.open"
        && open_body["target"]["module_id"] == "broca"
        && !scope.admits(&open_body)
    {
        let refusal = Frame::build_with_version(
            open.header.ver,
            FrameType::Error,
            open.header.flags,
            0,
            0,
            open.header.corr,
            serde_json::to_vec(&json!({
                "code": "scope_ended",
                "message": "the scope is live under another epoch",
            }))
            .unwrap(),
        )
        .unwrap();
        send_frame(&mut stream, refusal).await;
        match crate::subc_fake::read_frame(&mut stream).await {
            Ok(Some(next)) if next.header.ty == FrameType::Request => open = next,
            _ => return,
        }
        open_body = body(&open);
    }
    if open_body["op"] != "route.open" || open_body["target"]["module_id"] != "broca" {
        crate::subc_fake::serve_without_modules(stream, open).await;
        return;
    }
    assert_eq!(
        open_body["consumer_identity"],
        json!({"module_id":"aft", "launch_nonce":"test-launch-nonce"})
    );
    let session = open_body["identity"]["session"]
        .as_str()
        .unwrap()
        .to_owned();
    respond(
        &mut stream,
        &open,
        json!({"op":"route.open","route_channel":42,"route_epoch":1})
            .to_string()
            .into_bytes(),
    )
    .await;
    while let Ok(Some(request)) = crate::subc_fake::read_frame(&mut stream).await {
        if request.header.ty != FrameType::Request {
            continue;
        }
        let message = body(&request);
        let response = match message["method"].as_str() {
            Some("role.describe") => cortexkit_role_llm_runner::wire::reply_body(
                &json!({"capabilities":["delivery_order"]}),
            )
            .unwrap(),
            Some("session.send") => {
                let send_id = message["params"]["send_id"].as_str().unwrap();
                let result = cortexkit_role_llm_runner::send::SendReply::new("active")
                    .with_delivered(
                        cortexkit_role_llm_runner::send::Delivered::new("step").with_ref(send_id),
                    );
                if session == NOTICE_SESSION {
                    let moved = scope.lose_reply_and_move_to.swap(0, Ordering::SeqCst);
                    if moved != 0 {
                        scope.live_epoch.store(moved, Ordering::SeqCst);
                    }
                    let _ = notices.send((session.clone(), message));
                    if moved != 0 {
                        return;
                    }
                }
                cortexkit_role_llm_runner::wire::reply_body(&result).unwrap()
            }
            _ if message["op"] == "route.close" => return,
            _ => panic!("unexpected runner request: {message}"),
        };
        respond(&mut stream, &request, response).await;
    }
}

async fn respond(stream: &mut tokio::net::TcpStream, request: &Frame, body: Vec<u8>) {
    let h = &request.header;
    send_frame(
        stream,
        Frame::build_with_version(
            h.ver,
            FrameType::Response,
            h.flags,
            h.channel,
            h.epoch,
            h.corr,
            body,
        )
        .unwrap(),
    )
    .await;
}
