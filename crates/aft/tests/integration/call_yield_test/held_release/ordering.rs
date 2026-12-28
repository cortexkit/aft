//! Held release against the outcomes it races: the live handoff it must match,
//! a completion inside the release's commit window, a stored withdrawal, and
//! a release sent under another carrier.

use super::*;
use std::sync::mpsc as std_mpsc;

/// [`hold_bash`], also returning the held call's task ID.
pub(super) async fn hold_bash_task(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    root: &Path,
    name: &str,
) -> (String, std::path::PathBuf, i32, String) {
    let key = unique(name);
    let release = root.join(format!("{name}.release"));
    let pid_path = root.join(format!("{name}.pid"));
    call(stream, 1, 100, "bash", &key,
        json!({"description":"Wait across a runner restart", "command":held_command(&pid_path, &release), "wait":true,"timeout":60000}),
    ).await;
    let pid = read_pid(&pid_path).await;
    yield_restart_until_accepted(stream, inbox, 1, 200, &key).await;
    let held = answer(
        &inbox
            .reply(stream, 1, 100, Duration::from_secs(5), "restart hold")
            .await,
    );
    assert_eq!(held["held"]["yielded"], true, "{held}");
    let task = held["held"]["detail"]["task_id"]
        .as_str()
        .expect("held task ID")
        .to_owned();
    (key, release, pid, task)
}

/// Pause the release of `task` after its ledger commit, before its in-memory
/// update. The first channel reports the pause; sending on the second resumes.
fn pause_release_after_commit(task: &str) -> (std_mpsc::Receiver<()>, std_mpsc::Sender<()>) {
    let (arrived_tx, arrived) = std_mpsc::channel::<()>();
    let (proceed, proceed_rx) = std_mpsc::channel::<()>();
    let arrived_tx = std::sync::Mutex::new(arrived_tx);
    let proceed_rx = std::sync::Mutex::new(proceed_rx);
    aft::bash_background::held_release_hooks::set_after_ledger_commit(
        task,
        Some(std::sync::Arc::new(move || {
            arrived_tx.lock().unwrap().send(()).unwrap();
            proceed_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .expect("the test never resumed the release");
        })),
    );
    (arrived, proceed)
}

async fn wait_for_pause(arrived: std_mpsc::Receiver<()>) {
    tokio::task::spawn_blocking(move || arrived.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .expect("the release never reached its commit window");
}

/// Task IDs, timestamps and the remaining-time estimate differ between two
/// calls; every other byte of their replies must match.
pub(super) fn normalized(value: &Value) -> Value {
    let task = regex::Regex::new(r"bash-[0-9a-f]+").unwrap();
    let time = regex::Regex::new(r"\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(\.\d{3})?Z").unwrap();
    let remaining = regex::Regex::new(r"about [^;]+? remain").unwrap();
    let text = value.to_string();
    let text = task.replace_all(&text, "TASK");
    let text = time.replace_all(&text, "TIME");
    let text = remaining.replace_all(&text, "about N remain");
    let mut value: Value = serde_json::from_str(&text).unwrap();
    if let Some(structured) = value.get_mut("structuredContent") {
        structured["id"] = Value::Null;
    }
    value
}

#[test]
fn held_release_entry_is_the_live_person_handoff_reply() {
    run_claimed_release_test("held-release-live-reply", |input| async move {
        let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(stream, &root, 1, SESSION, broca(), &YIELD_CONSUMER).await;
        bind_head(stream, &root, 2, SESSION, broca(), &RELEASE_CONSUMER).await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;

        // A bash wait handed back live by a person's message: the reply the
        // held release below must match.
        let live_key = unique("live-handoff");
        let live_release = root.join("live-handoff.release");
        call(stream, 1, 50, "bash", &live_key,
            json!({"description":"Wait across a runner restart", "command":held_command(&root.join("live-handoff.pid"), &live_release), "wait":true, "timeout":60000}),
        ).await;
        let handoff = serde_json::to_vec(&yield_body(&live_key, PERSON_MESSAGE)).unwrap();
        request_handoff(stream, &mut inbox, 1, 60, &handoff).await;
        let live = body(
            &inbox
                .reply(stream, 1, 50, Duration::from_secs(5), "live handoff")
                .await,
        );

        let (key, release, _) = hold_bash(stream, &mut inbox, &root, "live-reply").await;
        send_yield(stream, 2, 300, &key).await;
        assert_eq!(
            answer(
                &inbox
                    .reply(stream, 2, 300, Duration::from_secs(5), "held release")
                    .await
            ),
            json!({"answer":"accepted"})
        );
        let released = late_result(stream, &mut inbox, 2, &key).await;
        std::fs::write(&live_release, "").unwrap();
        std::fs::write(&release, "").unwrap();

        let text = released["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Detached because a user message arrived.")
                && text.contains("(the `timeout` you passed)"),
            "the release must name the task's kill deadline: {text}"
        );
        assert_eq!(
            normalized(&released["content"]),
            normalized(&live["content"])
        );
        assert_eq!(
            normalized(&released).get("structuredContent"),
            normalized(&live).get("structuredContent")
        );
        send_connection_goodbye(stream).await;
    });
}

/// The release has committed its entry and the task's notice obligation but
/// not yet updated the task in memory when the command finishes. The call
/// still has one terminal entry and its session exactly one notice.
#[test]
fn completion_inside_the_release_commit_window_notifies_once() {
    run_claimed_release_test("held-release-commit-window", |mut input| async move {
        let listener = input.listener.into_std().unwrap();
        input.listener = TcpListener::from_std(listener.try_clone().unwrap()).unwrap();
        let runner_key = input.key.clone();
        let daemon_id = input.daemon_id;
        let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
        let (notices, mut received) = mpsc::unbounded_channel();
        let runner = tokio::spawn(serve_runner_notices(
            TcpListener::from_std(listener).unwrap(),
            runner_key,
            daemon_id,
            notices,
        ));
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(stream, &root, 1, NOTICE_SESSION, broca(), &YIELD_CONSUMER).await;
        bind_head(stream, &root, 2, NOTICE_SESSION, broca(), &RELEASE_CONSUMER).await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;
        let (key, release, pid, task) =
            hold_bash_task(stream, &mut inbox, &root, "commit-window").await;
        let ctx = daemon
            .executor
            .actor_context(&ProjectRootId::from_path(&root).unwrap())
            .unwrap();

        let (arrived, proceed) = pause_release_after_commit(&task);
        send_yield(stream, 2, 300, &key).await;
        wait_for_pause(arrived).await;

        std::fs::write(&release, "").unwrap();
        let registry = ctx.bash_background().clone();
        let finished = task.clone();
        tokio::time::timeout(Duration::from_secs(15), async {
            while !registry
                .notice_metadata(&finished)
                .is_some_and(|metadata| metadata.status.is_terminal())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the command did not finish inside the release window");
        assert!(!alive(pid));
        proceed.send(()).unwrap();

        let answer = answer(
            &inbox
                .reply(stream, 2, 300, Duration::from_secs(10), "held release")
                .await,
        );
        aft::bash_background::held_release_hooks::set_after_ledger_commit(&task, None);
        assert_eq!(answer, json!({"answer":"accepted"}));
        let entries = late_entries(stream, &mut inbox, 2, 301, &key).await;
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert!(entries[0]["result"]["content"]
            .to_string()
            .contains("Detached because a user message arrived."));

        let mut count = 0;
        let until = Instant::now() + Duration::from_secs(15);
        while count == 0 && Instant::now() < until {
            if let Ok(Some((_, notice))) =
                tokio::time::timeout(Duration::from_millis(100), received.recv()).await
            {
                assert!(notice.to_string().contains(&task), "{notice}");
                count += 1;
            }
        }
        while let Ok(Some((_, notice))) =
            tokio::time::timeout(Duration::from_secs(1), received.recv()).await
        {
            assert!(notice.to_string().contains(&task), "{notice}");
            count += 1;
        }
        assert_eq!(count, 1, "the session must get exactly one notice");
        assert_eq!(
            late_entries(stream, &mut inbox, 2, 302, &key).await.len(),
            1
        );
        runner.abort();
        send_connection_goodbye(stream).await;
    });
}

#[test]
fn held_release_after_a_withdrawal_is_unknown_call() {
    run_claimed_release_test("held-release-after-withdraw", |input| async move {
        let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(stream, &root, 1, SESSION, broca(), &YIELD_CONSUMER).await;
        bind_head(stream, &root, 2, SESSION, broca(), &RELEASE_CONSUMER).await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;
        let (key, release, _) = hold_bash(stream, &mut inbox, &root, "withdraw-first").await;
        request(
            stream,
            2,
            300,
            json!({"name":"tool.withdraw", "arguments":{"call_key":key}}),
        )
        .await;
        let withdrawn = answer(
            &inbox
                .reply(stream, 2, 300, Duration::from_secs(10), "withdraw")
                .await,
        );
        assert_eq!(withdrawn["answer"], "already_started", "{withdrawn}");

        send_yield(stream, 2, 301, &key).await;
        assert_eq!(
            answer(
                &inbox
                    .reply(
                        stream,
                        2,
                        301,
                        Duration::from_secs(5),
                        "release after withdraw"
                    )
                    .await
            ),
            json!({"answer":"unknown_call"})
        );
        std::fs::write(&release, "").unwrap();
        let result = late_result(stream, &mut inbox, 2, &key).await;
        assert!(
            !result
                .to_string()
                .contains("Detached because a user message arrived."),
            "a withdrawn call must not be released: {result}"
        );
        assert_eq!(
            late_entries(stream, &mut inbox, 2, 302, &key).await.len(),
            1
        );
        send_connection_goodbye(stream).await;
    });
}

#[test]
fn held_release_under_another_harness_is_refused() {
    run_claimed_release_test("held-release-other-harness", |input| async move {
        let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(stream, &root, 1, NOTICE_SESSION, broca(), &YIELD_CONSUMER).await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;
        let (key, release, pid) = hold_bash(stream, &mut inbox, &root, "other-harness").await;
        let _release = crate::helpers::ReleaseOnDrop::new(release.clone());
        bind_scoped(
            stream,
            &root,
            2,
            BindIdentity::new("pi", NOTICE_SESSION),
            broca(),
            &RELEASE_CONSUMER,
            head_stamp(),
        )
        .await;
        bind_head(stream, &root, 3, NOTICE_SESSION, broca(), &RELEASE_CONSUMER).await;

        send_yield(stream, 2, 300, &key).await;
        assert_eq!(
            answer(
                &inbox
                    .reply(
                        stream,
                        2,
                        300,
                        Duration::from_secs(5),
                        "cross-harness release"
                    )
                    .await
            ),
            json!({"answer":"not_yieldable","reason":"no_session_notice"})
        );
        assert!(alive(pid), "a refused release must not stop the command");
        assert!(late_entries(stream, &mut inbox, 3, 301, &key)
            .await
            .is_empty());

        std::fs::write(&release, "").unwrap();
        let result = late_result(stream, &mut inbox, 3, &key).await;
        assert!(
            result["content"].to_string().contains("released"),
            "the command's own result settles the call: {result}"
        );
        send_connection_goodbye(stream).await;
    });
}

#[test]
fn held_release_under_another_carrier_is_unknown_call() {
    run_claimed_release_test("held-release-other-carrier", |input| async move {
        let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(stream, &root, 1, SESSION, broca(), &YIELD_CONSUMER).await;
        let thalamus = Principal::Reserved {
            module_id: "thalamus".into(),
        };
        bind_head(stream, &root, 3, SESSION, thalamus, &RELEASE_CONSUMER).await;
        bind_head(stream, &root, 2, SESSION, broca(), &RELEASE_CONSUMER).await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;
        let (key, release, pid) = hold_bash(stream, &mut inbox, &root, "other-carrier").await;

        send_yield(stream, 3, 300, &key).await;
        assert_eq!(
            answer(
                &inbox
                    .reply(
                        stream,
                        3,
                        300,
                        Duration::from_secs(5),
                        "cross-carrier release"
                    )
                    .await
            ),
            json!({"answer":"unknown_call"})
        );
        assert!(alive(pid), "a refused release must not stop the command");
        assert!(late_entries(stream, &mut inbox, 2, 301, &key)
            .await
            .is_empty());

        // The call's own carrier can still release it.
        send_yield(stream, 2, 302, &key).await;
        assert_eq!(
            answer(
                &inbox
                    .reply(
                        stream,
                        2,
                        302,
                        Duration::from_secs(5),
                        "own carrier release"
                    )
                    .await
            ),
            json!({"answer":"accepted"})
        );
        std::fs::write(&release, "").unwrap();
        assert_eq!(
            late_entries(stream, &mut inbox, 2, 303, &key).await.len(),
            1
        );
        send_connection_goodbye(stream).await;
    });
}

/// A release that has committed when the daemon confirms its scope ended keeps
/// its one terminal entry: the scope's stop of the command adds none.
#[test]
fn confirmed_scope_end_inside_the_release_window_keeps_one_entry() {
    run_claimed_release_test("held-release-scope-end", |input| async move {
        let (mut daemon, _) =
            open_fake_daemon_session_with_ops(input, &[subc_protocol::scope::SCOPE_DESCRIBE_OP])
                .await;
        let root = daemon.root1.clone();
        write_config(&root);
        let stream = &mut daemon.stream;
        bind_head(stream, &root, 1, SESSION, broca(), &YIELD_CONSUMER).await;
        bind_head(stream, &root, 2, SESSION, broca(), &RELEASE_CONSUMER).await;
        let mut inbox = Inbox::default();
        wait_for_ledger(stream, &mut inbox, 1, 900).await;
        let (key, release, pid, task) =
            hold_bash_task(stream, &mut inbox, &root, "scope-end").await;
        let ctx = daemon
            .executor
            .actor_context(&ProjectRootId::from_path(&root).unwrap())
            .unwrap();

        let (arrived, proceed) = pause_release_after_commit(&task);
        send_yield(stream, 2, 300, &key).await;
        wait_for_pause(arrived).await;

        // Every route in the call's scope closes and the daemon confirms the
        // scope ended.
        for channel in [1, 2] {
            send_frame(
                stream,
                Frame::build(
                    FrameType::Goodbye,
                    control_flags(),
                    channel,
                    1,
                    250,
                    Vec::new(),
                )
                .unwrap(),
            )
            .await;
        }
        let describe = inbox
            .take(stream, Duration::from_secs(10), "scope.describe", |frame| {
                frame.header.ty == FrameType::Request
                    && frame.header.channel == 0
                    && body(frame)["op"] == "scope.describe"
            })
            .await;
        send_frame(
            stream,
            Frame::build(
                FrameType::Response,
                control_flags(),
                0,
                0,
                describe.header.corr,
                serde_json::to_vec(
                    &subc_protocol::session::ModuleControlResponseToModule::ScopeDescribe {
                        status: subc_protocol::scope::ScopeStatus::Ended,
                        scope_epoch: Some(1),
                        daemon_incarnation: "daemon-a".into(),
                        owner_synced: true,
                        owner_configured: true,
                        scope: None,
                    },
                )
                .unwrap(),
            )
            .unwrap(),
        )
        .await;
        let until = Instant::now() + Duration::from_secs(15);
        while alive(pid) {
            assert!(
                Instant::now() < until,
                "the confirmed scope end did not stop the command"
            );
            inbox.collect_for(stream, Duration::from_millis(50)).await;
        }
        proceed.send(()).unwrap();
        inbox.collect_for(stream, Duration::from_secs(2)).await;
        aft::bash_background::held_release_hooks::set_after_ledger_commit(&task, None);
        std::fs::write(&release, "").unwrap();

        if let Some(reply) = inbox
            .frames
            .iter()
            .find(|frame| frame.header.channel == 2 && frame.header.corr == 300)
        {
            assert_eq!(answer(reply), json!({"answer":"accepted"}));
        }
        let ledger_key = aft::db::call_ledger::Key {
            carrier: "reserved:broca".into(),
            call_key: key.clone(),
        };
        let row = {
            let db = ctx.db().expect("call ledger");
            let conn = db.lock().unwrap();
            aft::db::call_ledger::get(&conn, &ledger_key)
                .unwrap()
                .expect("ledger row")
        };
        assert_eq!(row.state, aft::db::call_ledger::State::Settled);
        let terminal = String::from_utf8(row.frame.expect("terminal frame").body).unwrap();
        assert!(
            terminal.contains("Detached because a user message arrived."),
            "the committed release must stay the call's one terminal entry: {terminal}"
        );
        send_connection_goodbye(stream).await;
    });
}
