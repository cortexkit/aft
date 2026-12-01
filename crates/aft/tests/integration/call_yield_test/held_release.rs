use super::*;

const RELEASE_CONSUMER: [&str; 4] = [
    "tool-result/v1",
    "held-reply/v1",
    "call-yield/v1",
    "held-release/v1",
];

fn broca() -> Principal {
    Principal::Reserved {
        module_id: "broca".into(),
    }
}

#[test]
fn held_release_after_runner_restart_uses_fresh_route() {
    run_subc_bridge_test_with_dispatch(
        "held-release-after-restart",
        Duration::from_secs(90),
        |input| async move {
            let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
            let root = daemon.root1.clone();
            write_config(&root);
            let stream = &mut daemon.stream;
            bind_head(stream, &root, 1, SESSION, broca(), &YIELD_CONSUMER).await;
            bind_head(stream, &root, 2, SESSION, broca(), &RELEASE_CONSUMER).await;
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
            std::fs::write(&release, "").unwrap();
            send_connection_goodbye(stream).await;
        },
        |_, _, _| {},
        yield_dispatch,
    );
}
