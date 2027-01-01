use super::super::super::super::repeat_breaker_test as repeat;
use super::*;

#[test]
fn personal_pi_external_access_ask_false_skips_the_outside_question() {
    run_subc_bridge_test(
        "personal_pi_external_access_ask_false_skips_the_outside_question",
        Duration::from_secs(60),
        |input| async move {
            std::fs::write(
                &input.user_config_path,
                r#"{"pi":{"external_access_ask":false},"file_access":{"outside_project":"ask"}}"#,
            )
            .unwrap();
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind_personal(&mut stream, &root1, CH, 410, "pi").await;
            let folder = tempfile::tempdir_in(root1.parent().unwrap()).unwrap();
            let outside = folder.path().join("outside-pi.txt");
            std::fs::write(&outside, "Pi can read this\n").unwrap();
            send(&mut stream, 411, "read", json!({"path":outside}), None).await;
            let (read, request) = question(&mut stream).await;
            assert_eq!(
                request["permission"], "read",
                "only the ordinary read rules should apply"
            );
            allow(&mut stream, read).await;
            let reply = terminal(&mut stream, 411).await;
            let text = tool_result_text(&reply);
            assert!(text.contains("Pi can read this"), "{text}");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_pi_external_access_ask_false_does_not_override_outside_refuse() {
    run_subc_bridge_test(
        "personal_pi_external_access_ask_false_does_not_override_outside_refuse",
        Duration::from_secs(60),
        |input| async move {
            std::fs::write(&input.user_config_path,
                r#"{"pi":{"external_access_ask":false},"file_access":{"outside_project":"refuse"}}"#,
            ).unwrap();
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind_personal(&mut stream, &root1, CH, 410, "pi").await;
            let folder = tempfile::tempdir_in(root1.parent().unwrap()).unwrap();
            let outside = folder.path().join("outside-pi.txt");
            std::fs::write(&outside, "closed outside content\n").unwrap();
            send(&mut stream, 411, "read", json!({"path":outside}), None).await;
            let reply = terminal(&mut stream, 411).await;
            assert!(tool_result_is_error(&reply));
            assert!(!tool_result_text(&reply).contains("closed outside content"));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_permission_repeats_count_only_terminal_answers() {
    run_subc_bridge_test(
        "personal_permission_repeats_count_only_terminal_answers",
        Duration::from_secs(60),
        |input| async move {
            outside::set_outside(&input, "ask");
            let FakeDaemonSession {
                mut stream,
                root1,
                executor,
                ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            repeat::shorten_repeat_span(&executor, &root1);
            let outside = root1.parent().unwrap().join("approved-content.txt");
            std::fs::write(&outside, "stable approved content\n").unwrap();
            let local = root1.join("untouched-after-decline.txt");
            std::fs::write(&local, "keep this\n").unwrap();
            let mut reads = Vec::new();
            let mut writes = Vec::new();
            let mut shells = Vec::new();
            for idx in 0..3 {
                if idx != 0 {
                    tokio::time::sleep(repeat::REPEAT_SPAN / 2).await;
                }
                let corr = 411 + idx * 3;
                send(&mut stream, corr, "read", json!({"path":outside}), None).await;
                let (read, request) = question(&mut stream).await;
                assert_eq!(request["permission"], "read");
                allow(&mut stream, read).await;
                let (external, request) = question(&mut stream).await;
                assert_eq!(request["permission"], "external_directory");
                allow(&mut stream, external).await;
                let reply = terminal(&mut stream, corr).await;
                assert!(!tool_result_is_error(&reply));
                reads.push(tool_result_text(&reply).to_owned());

                send(
                    &mut stream,
                    corr + 1,
                    "write",
                    json!({"path":local,"content":"blocked"}),
                    None,
                )
                .await;
                let (write, request) = question(&mut stream).await;
                assert_eq!(request["permission"], "edit");
                send_bash_elicitation_reply(
                    &mut stream,
                    CH,
                    write,
                    answer("decline", "rejected", "deny"),
                )
                .await;
                let reply = terminal(&mut stream, corr + 1).await;
                assert!(tool_result_is_error(&reply));
                writes.push(tool_result_text(&reply).to_owned());

                send(
                    &mut stream,
                    corr + 2,
                    "bash",
                    json!({"command":"echo forbidden > forbidden.txt"}),
                    None,
                )
                .await;
                let (shell, request) = question(&mut stream).await;
                assert_eq!(request["permission"], "shell");
                send_bash_elicitation_reply(
                    &mut stream,
                    CH,
                    shell,
                    answer("cancel", "rejected", "deny"),
                )
                .await;
                let reply = terminal(&mut stream, corr + 2).await;
                assert!(tool_result_is_error(&reply));
                shells.push(tool_result_text(&reply).to_owned());
            }
            // Refusing a write counts as a reply without erasing any of the reads.
            repeat::assert_third_call_steers("approved read", &reads, true);
            repeat::assert_third_call_steers("refused write", &writes, true);
            repeat::assert_third_call_steers("refused shell", &shells, true);
            assert_eq!(std::fs::read_to_string(local).unwrap(), "keep this\n");
            assert!(!root1.join("forbidden.txt").exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_inspect_releases_the_last_executor_thread_for_another_chat() {
    run_subc_bridge_test_inner(
        "personal_inspect_releases_the_last_executor_thread_for_another_chat",
        Duration::from_secs(60),
        Vec::new,
        |input| async move {
            use aft::commands::inspect::{
                deferred_inspect_test_lock, install_deferred_inspect_body_gate_for_request_for_test,
            };
            let _guard = deferred_inspect_test_lock();
            let FakeDaemonSession {
                mut stream,
                root1,
                root2,
                push_burst_root,
                executor,
                ..
            } = open_fake_daemon_session(input).await;
            let fixture = root1.join("README.md");
            std::fs::write(&fixture, "# Inspect fixture\n").unwrap();
            std::fs::write(root2.join("readme.txt"), "second chat can read\n").unwrap();
            bind(&mut stream, &root1).await;
            bind_chat(
                &mut stream,
                &root2,
                CH + 1,
                411,
                "opencode",
                "head",
                "other-personal-chat",
            )
            .await;
            bind_at(&mut stream, &push_burst_root, CH + 2, 414).await;

            let (occupied, occupying) = std::sync::mpsc::channel();
            let (release_worker, held) = std::sync::mpsc::channel::<()>();
            let _blocker = executor.submit(
                ProjectRootId::from_path(&push_burst_root).unwrap(),
                Lane::PureRead,
                "hold-one-worker".into(),
                Box::new(move |_| {
                    occupied.send(()).unwrap();
                    let _ = held.recv();
                    Response::success("hold-one-worker", json!({}))
                }),
            );
            occupying
                .recv_timeout(Duration::from_secs(5))
                .expect("one executor thread held");
            let (started, release_inspect) =
                install_deferred_inspect_body_gate_for_request_for_test(&format!("subc-{CH}-412"));
            send(
                &mut stream,
                412,
                "inspect",
                json!({"scope":"README.md", "sections":["todos"]}),
                None,
            )
            .await;
            let (ask, request) = question(&mut stream).await;
            assert_eq!(request["permission"], "read");
            allow(&mut stream, ask).await;
            started
                .recv_timeout(Duration::from_secs(5))
                .expect("approved inspect entered its body");

            tokio::time::timeout(Duration::from_secs(4), async {
                send_at(&mut stream, CH + 1, 413, json!({
                    "name":"read", "arguments":{"path":"readme.txt"}, "call_key":"concurrent-read",
                })).await;
                let (read, request) = question_at(&mut stream, CH + 1).await;
                assert_eq!(request["permission"], "read");
                send_bash_elicitation_reply(
                    &mut stream,
                    CH + 1,
                    read,
                    answer("accept", "allowed", "allow"),
                )
                .await;
                let reply = terminal(&mut stream, 413).await;
                assert!(tool_result_text(&reply).contains("second chat can read"));
            })
            .await
            .expect("another chat must finish before the held inspect or executor job");
            release_inspect.send(()).unwrap();
            drop(release_worker);
            let reply = terminal(&mut stream, 412).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        true,
        None,
        bridge_dispatch,
        ExecutorConfig {
            pool_size: 2,
            ..bridge_executor_config()
        },
        None,
        None,
        None,
    );
}
