use super::*;

pub(super) fn set_outside(input: &FakeDaemonInput, setting: &str) {
    std::fs::write(
        &input.user_config_path,
        json!({"file_access":{"outside_project":setting}}).to_string(),
    )
    .unwrap();
}

#[test]
fn personal_ask_to_change_opencode_defers_to_host_rules_for_outside_reads() {
    run_subc_bridge_test(
        "personal_ask_to_change_opencode_defers_to_host_rules_for_outside_reads",
        Duration::from_secs(60),
        |input| async move {
            set_outside(&input, "ask_to_change");
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind_at(&mut stream, &root1, CH + 1, 410).await;
            bind_chat(
                &mut stream,
                &root1,
                CH,
                411,
                "opencode",
                "worker",
                "personal-outside-subagent",
            )
            .await;

            for (index, outcome) in ["denied_by_rule", "declined", "allowed"]
                .into_iter()
                .enumerate()
            {
                let path = root1.parent().unwrap().join(format!("outside-{index}.txt"));
                let marker = "secret outside test marker";
                std::fs::write(&path, marker).unwrap();
                let corr = 420 + index as u64;
                send(&mut stream, corr, "read", json!({"path":path}), None).await;
                let (rule, request) = question(&mut stream).await;
                assert_eq!(request["permission"], "external_directory", "{request}");
                assert_eq!(request["patterns"], json!([path]));
                assert_eq!(request["rules_only"], true);
                let allowed = outcome == "allowed";
                let reply = if allowed {
                    answer("accept", outcome, "allow")
                } else {
                    answer("decline", outcome, "deny")
                };
                send_bash_elicitation_reply(&mut stream, CH, rule, reply).await;
                if allowed {
                    let (read, request) = question(&mut stream).await;
                    assert_eq!(request["permission"], "read");
                    allow(&mut stream, read).await;
                }
                let response = terminal(&mut stream, corr).await;
                assert_eq!(tool_result_text(&response).contains(marker), allowed);
                assert_eq!(tool_result_is_error(&response), !allowed);
            }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_ask_to_change_pi_keeps_reads_free_but_asks_for_mixed_move() {
    run_subc_bridge_test(
        "personal_ask_to_change_pi_keeps_reads_free_but_asks_for_mixed_move",
        Duration::from_secs(60),
        |input| async move {
            let parent = input.root1.parent().unwrap();
            let config = parent.join("outside-gh-config");
            std::fs::create_dir(&config).unwrap();
            let closed_login = config.join("hosts.yml");
            std::fs::write(&closed_login, "closed login marker").unwrap();
            std::fs::write(
                &input.user_config_path,
                json!({"file_access":{"outside_project":"ask_to_change"},
                       "disabled_tools":[],
                       "bash":{"env":{"GH_CONFIG_DIR":config}}})
                .to_string(),
            )
            .unwrap();
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind_personal(&mut stream, &root1, CH, 410, "pi").await;
            let outside = root1.parent().unwrap().join("approved-content.txt");
            let marker = "ordinary outside file";
            std::fs::write(&outside, marker).unwrap();
            send(&mut stream, 411, "read", json!({"path":outside}), None).await;
            // With `allow`, Pi still receives a read check from its host, but
            // AFT does not ask a separate question about outside access.
            let (read, request) = question(&mut stream).await;
            assert_eq!(request["permission"], "read", "{request}");
            allow(&mut stream, read).await;
            let response = terminal(&mut stream, 411).await;
            assert!(tool_result_text(&response).contains(marker));

            send(&mut stream, 412, "read", json!({"path":closed_login}), None).await;
            let response = terminal(&mut stream, 412).await;
            assert!(tool_result_is_error(&response));
            assert!(!tool_result_text(&response).contains("closed login marker"));

            let source = root1.join("move-source.txt");
            let destination = outside.with_file_name("move-destination.txt");
            std::fs::write(&source, "from inside the project").unwrap();
            send(
                &mut stream,
                413,
                "move",
                json!({"path":source,"destination":destination}),
                None,
            )
            .await;
            let (ask, request) = question(&mut stream).await;
            assert_eq!(request["permission"], "external_directory", "{request}");
            assert_ne!(request["rules_only"], true);
            assert!(source.exists() && !destination.exists());
            send_bash_elicitation_reply(
                &mut stream,
                CH,
                ask,
                answer("decline", "declined", "deny"),
            )
            .await;
            assert!(tool_result_is_error(&terminal(&mut stream, 413).await));
            assert!(source.exists() && !destination.exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_ask_to_change_deferred_search_and_inspect_cover_inside_and_outside() {
    run_subc_bridge_production_test_with_dispatch(
        "personal_ask_to_change_deferred_search_and_inspect_cover_inside_and_outside",
        Duration::from_secs(90),
        |input| async move {
            set_outside(&input, "ask_to_change");
            let FakeDaemonSession {
                mut stream,
                root1,
                root2,
                executor,
                ..
            } = open_fake_daemon_session(input).await;
            for (index, (harness, root)) in
                [("opencode", root1), ("pi", root2)].into_iter().enumerate()
            {
                let channel = CH + index as u16;
                let corr = 430 + index as u64 * 10;
                let outside = root
                    .parent()
                    .unwrap()
                    .join(format!("cold-outside-{harness}"));
                std::fs::create_dir(&outside).unwrap();
                let local = root.join("inside.rs");
                let external = outside.join("outside.rs");
                for path in [&local, &external] {
                    std::fs::write(path, "pub fn paired_probe() {}\n").unwrap();
                }
                let root_id = ProjectRootId::from_path(&root).unwrap();
                let hold = aft_index::data_layer::runtime::hold_builds_for_test(
                    &root.canonicalize().unwrap(),
                );
                bind_chat_configured(
                    &mut stream,
                    &root,
                    channel,
                    corr,
                    harness,
                    "head",
                    &format!("cold-{harness}"),
                    json!({"indexes":{"trigram":true,"semantic":false,"callgraph":false}}),
                )
                .await;
                let actor = executor.actor_context(&root_id).unwrap();
                let checkout = actor.data_checkout().expect("bound text checkout");
                checkout.request_refresh();
                assert!(aft::commands::semantic_search::first_text_index_wait_needed(&actor));

                send_at(
                    &mut stream,
                    channel,
                    corr + 1,
                    json!({"name":"search", "preset":"head", "call_key":format!("cold-search-{corr}"),
                        "arguments":{"query":"paired_probe","path":outside}}),
                )
                .await;
                // The normal dispatcher refuses this search, so a successful
                // reply proves the cold call went through the deferred handler.
                let (replies, asks) = read_rules::answers(&mut stream, &[corr + 1]).await;
                drop(hold);
                let text = tool_result_text(&replies[0]);
                assert!(!tool_result_is_error(&replies[0]), "{harness}: {text}");
                assert!(text.contains("outside.rs"), "{text}");
                assert_outside_rules(harness, &asks);

                send_at(
                    &mut stream,
                    channel,
                    corr + 2,
                    json!({"name":"inspect", "preset":"head", "call_key":format!("mixed-inspect-{corr}"),
                        "arguments":{"scope":[local,external],"sections":["todos"]}}),
                )
                .await;
                let (replies, asks) = read_rules::answers(&mut stream, &[corr + 2]).await;
                let text = tool_result_text(&replies[0]);
                assert!(!tool_result_is_error(&replies[0]), "{harness}: {text}");
                assert!(
                    text.contains("scope: 2 roots, 2 files"),
                    "{harness}: {text}"
                );
                assert_outside_rules(harness, &asks);
            }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        read_rules::dispatch_only_deferred_probe,
    );
}

fn assert_outside_rules(harness: &str, asks: &[Value]) {
    let mut outside = asks
        .iter()
        .filter(|ask| {
            matches!(
                ask["permission"].as_str(),
                Some("external_directory" | "aft_search_external")
            )
        })
        .peekable();
    assert_eq!(outside.peek().is_some(), harness == "opencode", "{asks:?}");
    for ask in outside {
        assert_eq!(harness, "opencode", "no Pi outside question: {ask}");
        assert_eq!(
            ask["rules_only"], true,
            "unexpected outside question: {ask}"
        );
    }
}
