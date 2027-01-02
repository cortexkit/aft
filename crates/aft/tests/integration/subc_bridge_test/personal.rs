use super::super::*;
use std::path::Path;

const META: &str = "cortexkit/harness-permission";
pub(in crate::subc_bridge_test) const CH: u16 = 21;

#[cfg(unix)]
#[path = "personal/vectors.rs"]
mod vectors;

#[path = "personal/approval.rs"]
mod approval;
#[path = "personal/documents.rs"]
mod documents;
#[path = "personal/mutations.rs"]
mod mutations;
#[path = "personal/outside.rs"]
mod outside;
#[path = "personal/read_rules.rs"]
mod read_rules;

async fn bound_text_checkout(
    actor: &AppContext,
) -> Arc<aft_index::data_layer::runtime::DataCheckout> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(checkout) = actor.data_checkout() {
                if checkout.checkout().planes().text {
                    return checkout;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("bound text checkout")
}

pub(in crate::subc_bridge_test) async fn bind(
    stream: &mut tokio::net::TcpStream,
    root: &std::path::Path,
) {
    bind_at(stream, root, CH, 410).await;
}

async fn bind_at(
    stream: &mut tokio::net::TcpStream,
    root: &std::path::Path,
    channel: u16,
    corr: u64,
) {
    bind_personal(stream, root, channel, corr, "opencode").await;
}

async fn bind_personal(
    stream: &mut tokio::net::TcpStream,
    root: &std::path::Path,
    channel: u16,
    corr: u64,
    harness: &str,
) {
    bind_chat(
        stream,
        root,
        channel,
        corr,
        harness,
        "head",
        "personal-test",
    )
    .await;
}

async fn bind_chat(
    stream: &mut tokio::net::TcpStream,
    root: &std::path::Path,
    channel: u16,
    corr: u64,
    harness: &str,
    kind: &str,
    session: &str,
) {
    bind_chat_configured(
        stream,
        root,
        channel,
        corr,
        harness,
        kind,
        session,
        minimal_bind_doc(),
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(in crate::subc_bridge_test) async fn bind_chat_configured(
    stream: &mut tokio::net::TcpStream,
    root: &std::path::Path,
    channel: u16,
    corr: u64,
    harness: &str,
    kind: &str,
    session: &str,
    config: Value,
) {
    write_bind_project_config(root, &config);
    let mut body = chat_bind_body(root, channel, harness, kind, session);
    aft::subc::stamp_bind_project_for_test(&mut body);
    send_control_request(stream, corr, body).await;
    expect_route_bind_ack(stream, corr).await;
}

fn chat_bind_body(root: &Path, channel: u16, harness: &str, kind: &str, session: &str) -> Value {
    let host = Principal::Reserved {
        module_id: "thalamus-harness".into(),
    };
    let mut stamp = json!({
        "kind":kind, "ref":session, "scope_epoch":1,
        "owner":host, "owner_authorized":false,
        "attributes":{"personal":true},
    });
    if kind == "worker" {
        stamp["parent"] = json!({"owner":host,"ref":"personal-test","scope_epoch":1});
        stamp["parent_state"] = json!("linked");
    }
    let mut body = serde_json::to_value(ModuleControlRequest::RouteBind {
        route_channel: channel,
        epoch: 1,
        target: RouteTarget::ToolProvider {
            module_id: "aft".into(),
        },
        identity: BindIdentity::new(harness, session),
        principal: Some(host.clone()),
        consumer_capabilities: Some(vec!["asks_person/v1".into()]),
        admission_facts: Default::default(),
        scope: Some(serde_json::from_value(stamp).unwrap()),
        role_versions: Some(std::collections::BTreeMap::from([(
            "tool-provider".into(),
            "v1".into(),
        )])),
        call_mode: None,
    })
    .unwrap();
    aft::subc::stamp_bind_workdir_for_test(&mut body, root);
    body
}

#[test]
fn personal_chat_asks_and_reads_from_its_stamped_workdir() {
    run_subc_bridge_test(
        "personal_chat_asks_and_reads_from_its_stamped_workdir",
        Duration::from_secs(30),
        |input| async move {
            let FakeDaemonSession {
                mut stream,
                root1,
                root2,
                ..
            } = open_fake_daemon_session(input).await;
            std::fs::write(root1.join("story.txt"), "wrong chat\n").unwrap();
            std::fs::write(root2.join("story.txt"), "stamped chat\n").unwrap();
            let bind = chat_bind_body(&root2, CH, "opencode", "head", "personal-workdir");
            send_control_request(&mut stream, 410, bind).await;
            expect_route_bind_ack(&mut stream, 410).await;
            send_envelope(
                &mut stream,
                411,
                json!({"name":"read", "arguments":{"path":"story.txt"}}),
            )
            .await;
            let (ask, read) = question(&mut stream).await;
            assert_eq!(read["permission"], "read");
            assert_eq!(read["patterns"], json!(["story.txt"]));
            allow(&mut stream, ask).await;
            assert!(tool_result_text(&terminal(&mut stream, 411).await).contains("stamped chat"));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_disabled_tool_is_hidden_and_refused_at_dispatch() {
    run_subc_bridge_production_test_with_user_config(
        "personal_disabled_tool_is_hidden_and_refused_at_dispatch",
        Duration::from_secs(30),
        r#"{ "disabled_tools": ["read"] }"#,
        |input| async move {
            let user_config = input.user_config_path.clone();
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            std::fs::write(root1.join("private.txt"), "not sent to the chat\n").unwrap();
            bind_personal(&mut stream, &root1, CH, 410, "opencode2").await;

            send_envelope(
                &mut stream,
                411,
                json!({"op":"tool.catalog","preset":"head"}),
            )
            .await;
            let catalog = read_frame_timeout(&mut stream, "personal catalog").await;
            assert_eq!(catalog.header.corr, 411);
            let catalog: Value = serde_json::from_slice(&catalog.body).unwrap();
            let names = catalog["tools"].as_array().unwrap();
            assert!(names.iter().any(|tool| tool["name"] == "write"));
            assert!(!names.iter().any(|tool| tool["name"] == "read"));

            for corr in [412, 413] {
                send(
                    &mut stream,
                    corr,
                    "read",
                    json!({"path":"private.txt"}),
                    None,
                )
                .await;
                let reply = read_frame_timeout(&mut stream, "personal read refusal").await;
                assert_eq!(reply.header.corr, corr);
                assert_eq!(reply.header.ty, FrameType::Error);
                let reply: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(reply["code"], "tool_disabled", "{reply}");
                if corr == 412 {
                    // This setting stays unchanged in the running module even
                    // when the service offers an updated settings view.
                    std::fs::write(&user_config, r#"{ "disabled_tools": [] }"#).unwrap();
                    service_peer::publish_user_config_requiring_restart(&mut stream).await;
                }
            }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        bridge_dispatch,
    );

    // The service starts a fresh module with the new view after the refusal.
    run_subc_bridge_production_test_with_user_config(
        "personal_disabled_tool_is_enabled_after_module_restart",
        Duration::from_secs(30),
        r#"{ "disabled_tools": [] }"#,
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            std::fs::write(root1.join("private.txt"), "not sent to the chat\n").unwrap();
            bind_chat(
                &mut stream,
                &root1,
                CH + 1,
                414,
                "opencode2",
                "head",
                "new-chat",
            )
            .await;
            send_at(
                &mut stream,
                CH + 1,
                415,
                json!({
                    "name":"read", "preset":"head", "call_key":"enabled-read",
                    "arguments":{"path":"private.txt"},
                }),
            )
            .await;
            let (corr, request) = question_at(&mut stream, CH + 1).await;
            assert_eq!(request["permission"], "read");
            send_bash_elicitation_reply(
                &mut stream,
                CH + 1,
                corr,
                answer("accept", "allowed", "allow"),
            )
            .await;
            let reply = read_frame_timeout(&mut stream, "personal read after reconnect").await;
            assert_eq!(reply.header.corr, 415);
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert!(tool_result_text(&reply).contains("not sent to the chat"));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        bridge_dispatch,
    );
}

#[test]
fn old_native_commands_are_unknown_on_remaining_service_routes() {
    run_subc_bridge_production_test(
        "old_native_commands_are_unknown_on_remaining_service_routes",
        Duration::from_secs(30),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            send_route_bind_with_session_and_doc(
                &mut stream,
                1,
                10,
                &root1,
                "runner",
                minimal_bind_doc(),
            )
            .await;
            expect_route_bind_ack(&mut stream, 10).await;
            send_route_bind_with_harness_session_principal_and_doc(
                &mut stream,
                2,
                20,
                &root1,
                "runner",
                "unverified",
                Some(Principal::Unverified),
                minimal_bind_doc(),
            )
            .await;
            expect_route_bind_ack(&mut stream, 20).await;
            bind_personal(&mut stream, &root1, CH, 30, "opencode2").await;

            send_at(&mut stream, 1, 40, json!({"op":"bg_events"})).await;
            let reply = read_frame_timeout(&mut stream, "retired background stream").await;
            assert_eq!(reply.header.corr, 40);
            assert_eq!(reply.header.ty, FrameType::Error);
            let reply: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply["code"], "unknown_op", "{reply}");

            for (i, name) in [
                "bash_abort_inflight",
                "bash_drain_completions",
                "bash_ack_completions",
                "undo_preview",
                "checkpoint_paths",
                "safety_purge_paths",
                "bash_notify",
                "bash_unnotify",
                "bash_wait_detach",
                "bash_regex_match",
                "bash_artifact_owned",
                "outside_grant_covers",
                "bash_owned_tasks",
                "inspect_tier2_run",
                "hashline_preflight",
            ]
            .into_iter()
            .enumerate()
            {
                let corr = 100 + i as u64 * 3;
                let arguments = json!({});
                let trusted =
                    call_tool_response(&mut stream, 1, corr, name, arguments.clone(), name).await;
                assert_tool_error_code(&trusted, "unknown_tool", name);
                let unverified =
                    call_tool_frame(&mut stream, 2, corr + 1, name, arguments.clone(), name).await;
                let reply: Value = serde_json::from_slice(&unverified.body).unwrap();
                assert_eq!(reply["isError"], true, "{name}: {reply}");
                assert!(reply.get("structuredContent").is_none(), "{name}: {reply}");
                assert!(
                    reply["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("not in the AFT tool manifest"),
                    "{name}: {reply}"
                );
                send(&mut stream, corr + 2, name, arguments, None).await;
                let personal = read_frame_timeout(&mut stream, name).await;
                assert_eq!(personal.header.corr, corr + 2);
                assert_eq!(personal.header.ty, FrameType::Error);
                let reply: Value = serde_json::from_slice(&personal.body).unwrap();
                assert_eq!(reply["code"], "unknown_tool", "{name}: {reply}");
            }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_subagent_reads_and_asks_before_editing() {
    personal_subagent_read_and_edit(
        "personal_subagent_reads_and_asks_before_editing",
        "opencode2",
    );
}

#[test]
fn personal_pi_subagent_reads_and_asks_before_editing() {
    personal_subagent_read_and_edit("personal_pi_subagent_reads_and_asks_before_editing", "pi");
}

fn personal_subagent_read_and_edit(name: &'static str, harness: &'static str) {
    run_subc_bridge_test(
        name,
        Duration::from_secs(60),
        move |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind_personal(&mut stream, &root1, CH + 1, 410, harness).await;
            bind_chat(
                &mut stream,
                &root1,
                CH,
                411,
                harness,
                "worker",
                "personal-subagent",
            )
            .await;
            let file = root1.join("story.txt");
            std::fs::write(&file, "first draft\n").unwrap();

            send_envelope(
                &mut stream,
                412,
                json!({
                    "name":"read", "arguments":{"path":"story.txt"}, "call_key":"child-read",
                }),
            )
            .await;
            let (ask, read) = question(&mut stream).await;
            assert_eq!(read["permission"], "read");
            assert_eq!(read["in_reply_to"], 412);
            assert_eq!(read["call_key"], "child-read");
            allow(&mut stream, ask).await;
            assert!(tool_result_text(&terminal(&mut stream, 412).await).contains("first draft"));

            send_envelope(&mut stream, 413, json!({
                "name":"edit", "preset":"worker", "call_key":"child-edit",
                "arguments":{"path":"story.txt", "edits":[{"oldString":"first draft","newString":"final draft"}]},
            })).await;
            let (ask, edit) = question(&mut stream).await;
            assert_eq!(edit["permission"], "edit");
            assert_eq!(edit["patterns"], json!(["story.txt"]));
            assert_eq!(edit["in_reply_to"], 413);
            assert_eq!(edit["call_key"], "child-edit");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "first draft\n");
            allow(&mut stream, ask).await;
            let response = terminal(&mut stream, 413).await;
            assert!(
                !tool_result_is_error(&response),
                "{}",
                tool_result_text(&response)
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "final draft\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_opencode_allow_checks_host_rules_before_reading() {
    run_subc_bridge_test(
        "personal_trial_opencode_allow_checks_host_rules_before_reading",
        Duration::from_secs(60),
        |input| async move {
            std::fs::write(
                &input.user_config_path,
                r#"{"file_access":{"outside_project":"allow"}}"#,
            )
            .unwrap();
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind_personal(&mut stream, &root1, CH, 410, "opencode").await;
            let outside = root1.parent().unwrap().join("rules-only.txt");
            std::fs::write(&outside, "outside permission proof\n").unwrap();
            send(&mut stream, 411, "read", json!({"path":outside}), None).await;
            let (external, request) = question(&mut stream).await;
            assert_eq!(request["permission"], "external_directory");
            assert_eq!(request["patterns"], outside_patterns(&outside));
            assert_eq!(request["rules_only"], true);
            send_bash_elicitation_reply(
                &mut stream,
                CH,
                external,
                answer("decline", "denied_by_rule", "deny"),
            )
            .await;
            let result = terminal(&mut stream, 411).await;
            assert!(tool_result_is_error(&result));
            assert!(!tool_result_text(&result).contains("outside permission proof"));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_pi_headless_only_allows_outside_questions() {
    run_subc_bridge_test(
        "personal_trial_pi_headless_only_allows_outside_questions",
        Duration::from_secs(60),
        |input| async move {
            outside::set_outside(&input, "ask");
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind_personal(&mut stream, &root1, CH, 410, "pi").await;
            let outside = root1.parent().unwrap().join("headless.txt");
            std::fs::write(&outside, "outside permission proof\n").unwrap();
            let no_screen = answer("cancel", "unavailable", "deny");
            send(&mut stream, 411, "read", json!({"path":outside}), None).await;
            let (external, request) = question(&mut stream).await;
            assert_eq!(request["title"], "Allow outside access?");
            assert_eq!(request["permission"], "external_directory");
            send_bash_elicitation_reply(&mut stream, CH, external, no_screen.clone()).await;
            let (read, request) = question(&mut stream).await;
            assert_eq!(request["permission"], "read");
            allow(&mut stream, read).await;
            assert!(tool_result_text(&terminal(&mut stream, 411).await)
                .contains("outside permission proof"));

            send(
                &mut stream,
                412,
                "write",
                json!({"path":"must-not-write.txt","content":"not approved"}),
                None,
            )
            .await;
            let (write, request) = question(&mut stream).await;
            assert_eq!(request["permission"], "edit");
            send_bash_elicitation_reply(&mut stream, CH, write, no_screen).await;
            assert!(tool_result_is_error(&terminal(&mut stream, 412).await));
            assert!(!root1.join("must-not-write.txt").exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_patch_rechecks_every_file_before_the_first_write() {
    run_subc_bridge_test(
        "personal_trial_patch_rechecks_every_file_before_the_first_write",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let first = root1.join("first.txt");
            let second = root1.join("second.txt");
            std::fs::write(&second, "before\ncontext\n").unwrap();
            let patch = "*** Begin Patch\n*** Add File: first.txt\n+new file\n*** Update File: second.txt\n@@\n-before\n+after\n*** End Patch";
            send(&mut stream, 411, "patch", json!({"patchText":patch}), None).await;
            let (approval, request) = question(&mut stream).await;
            assert_eq!(request["permission"], "edit");
            assert_eq!(request["patterns"], json!(["first.txt", "second.txt"]));
            std::fs::write(&second, "before\nchanged context\n").unwrap();
            allow(&mut stream, approval).await;
            let (retry, request) = question(&mut stream).await;
            assert_ne!(retry, approval);
            assert_eq!(request["in_reply_to"], 411);
            assert!(
                !first.exists(),
                "adding another file was not authorized by the new preview yet"
            );
            allow(&mut stream, retry).await;
            assert!(!tool_result_is_error(&terminal(&mut stream, 411).await));
            assert_eq!(std::fs::read_to_string(first).unwrap(), "new file\n");
            assert_eq!(
                std::fs::read_to_string(second).unwrap(),
                "after\nchanged context\n"
            );
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_patch_asks_with_a_cut_diff_when_the_patch_is_large() {
    run_subc_bridge_test(
        "personal_trial_patch_asks_with_a_cut_diff_when_the_patch_is_large",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let large = root1.join("large.txt");
            let tail = root1.join("tail.txt");
            std::fs::write(&large, format!("{}\n", "é".repeat(150_000))).unwrap();
            std::fs::write(&tail, "second\n").unwrap();
            let patch = "*** Begin Patch\n*** Delete File: large.txt\n*** Delete File: tail.txt\n*** End Patch";
            send(&mut stream, 411, "patch", json!({"patchText":patch}), None).await;
            let (approval, request) = question(&mut stream).await;
            assert_eq!(request["permission"], "edit");
            assert_eq!(request["patterns"], json!(["large.txt", "tail.txt"]));
            let diff = request["metadata"]["diff"].as_str().unwrap();
            assert!(diff.contains("large.txt"));
            assert!(diff.ends_with("2 files not shown in full (diff truncated)"));
            assert!((250 * 1024..=256 * 1024).contains(&diff.len()));
            assert!(large.is_file() && tail.is_file());
            allow(&mut stream, approval).await;
            assert!(!tool_result_is_error(&terminal(&mut stream, 411).await));
            assert!(!large.exists() && !tail.exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_patch_with_a_failed_preview_cannot_write() {
    run_subc_bridge_test(
        "personal_trial_patch_with_a_failed_preview_cannot_write",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let untouched = root1.join("untouched.txt");
            std::fs::write(&untouched, "actual\n").unwrap();
            let patch = "*** Begin Patch\n*** Add File: not-added.txt\n+new file\n*** Update File: untouched.txt\n@@\n-absent\n+replacement\n*** End Patch";
            send(&mut stream, 411, "patch", json!({"patchText":patch}), None).await;
            let reply = terminal(&mut stream, 411).await;
            assert!(tool_result_is_error(&reply), "{}", tool_result_text(&reply));
            assert!(!root1.join("not-added.txt").exists());
            assert_eq!(std::fs::read_to_string(untouched).unwrap(), "actual\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_glob_edit_asks_with_the_same_cut_diff_budget_as_patch() {
    run_subc_bridge_test(
        "personal_trial_glob_edit_asks_with_the_same_cut_diff_budget_as_patch",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let large = root1.join("large.txt");
            let tail = root1.join("tail.txt");
            let original = format!("draft {}\n", "é".repeat(150_000));
            std::fs::write(&large, &original).unwrap();
            std::fs::write(&tail, "draft\n").unwrap();
            send(&mut stream, 411, "edit", json!({"path":"*.txt","edits":[{"oldString":"draft","newString":"final","replaceAll":true}]}), None).await;
            let (approval, request) = question(&mut stream).await;
            assert_eq!(request["patterns"], json!(["large.txt", "tail.txt"]));
            let diff = request["metadata"]["diff"].as_str().unwrap();
            assert!((250 * 1024..=256 * 1024).contains(&diff.len()));
            assert!(diff.ends_with("2 files not shown in full (diff truncated)"));
            assert!(std::fs::read_to_string(&large).unwrap() == original);
            allow(&mut stream, approval).await;
            let reply = terminal(&mut stream, 411).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert!(std::fs::read_to_string(large)
                .unwrap()
                .starts_with("final "));
            assert_eq!(std::fs::read_to_string(tail).unwrap(), "final\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

fn shell_rule_denial_for_harness(name: &'static str, harness: &'static str) {
    run_subc_bridge_test(
        name,
        Duration::from_secs(60),
        move |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind_personal(&mut stream, &root1, CH, 410, harness).await;
            let command = "printf denied > must-not-run.txt";
            send(&mut stream, 411, "bash", json!({"command":command}), None).await;
            let (approval, request) = question(&mut stream).await;
            assert_eq!(
                request["permission"], "shell",
                "the existing shell rule would not match an action named bash"
            );
            assert_eq!(request["patterns"], json!([command, "printf denied"]));
            send_bash_elicitation_reply(
                &mut stream,
                CH,
                approval,
                answer("decline", "denied_by_rule", "deny"),
            )
            .await;
            assert!(tool_result_is_error(&terminal(&mut stream, 411).await));
            assert!(!root1.join("must-not-run.txt").exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_opencode_applies_the_shell_deny_rule() {
    shell_rule_denial_for_harness(
        "personal_trial_opencode_applies_the_shell_deny_rule",
        "opencode",
    );
}

#[test]
fn personal_trial_opencode2_applies_the_shell_deny_rule() {
    shell_rule_denial_for_harness(
        "personal_trial_opencode2_applies_the_shell_deny_rule",
        "opencode2",
    );
}

#[test]
fn personal_trial_outline_omits_a_source_denied_by_read_rules() {
    run_subc_bridge_test(
        "personal_trial_outline_omits_a_source_denied_by_read_rules",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let target = root1.join("sources");
            std::fs::create_dir(&target).unwrap();
            std::fs::write(
                target.join("allowed.ts"),
                "export function allowedOutlineSymbol() {}\n",
            )
            .unwrap();
            std::fs::write(
                target.join("denied.ts"),
                "export function deniedOutlineSymbol() {}\n",
            )
            .unwrap();
            send(
                &mut stream,
                411,
                "outline",
                json!({"target":"sources"}),
                None,
            )
            .await;
            let mut denied = false;
            for _ in 0..2 {
                let (corr, request) = question(&mut stream).await;
                assert_eq!(request["permission"], "read");
                if request["patterns"] == json!(["sources/denied.ts"]) {
                    denied = true;
                    send_bash_elicitation_reply(
                        &mut stream,
                        CH,
                        corr,
                        answer("decline", "denied_by_rule", "deny"),
                    )
                    .await;
                } else {
                    assert_eq!(request["patterns"], json!(["sources/allowed.ts"]));
                    allow(&mut stream, corr).await;
                }
            }
            let result = terminal(&mut stream, 411).await;
            assert!(denied);
            assert!(
                !tool_result_is_error(&result),
                "{}",
                tool_result_text(&result)
            );
            let text = tool_result_text(&result);
            assert!(text.contains("allowedOutlineSymbol"));
            assert!(!text.contains("deniedOutlineSymbol"));
            assert!(text.contains("1 files left out by read rules."));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

async fn send(
    stream: &mut tokio::net::TcpStream,
    corr: u64,
    name: &str,
    args: Value,
    deadline: Option<Duration>,
) {
    let mut body = json!({"name":name, "arguments":args, "preset":"head", "call_key":format!("personal-{corr}")});
    if let Some(deadline) = deadline {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        body["deadline_ms"] = json!((now + deadline).as_millis() as u64);
    }
    send_envelope(stream, corr, body).await;
}

async fn send_envelope(stream: &mut tokio::net::TcpStream, corr: u64, body: Value) {
    send_at(stream, CH, corr, body).await;
}

async fn request_head_catalog(stream: &mut tokio::net::TcpStream, channel: u16, corr: u64) {
    send_at(
        stream,
        channel,
        corr,
        json!({"name":"tool.catalog", "arguments":{"preset":"head"}}),
    )
    .await;
    let reply = read_frame_timeout(stream, "personal head catalog").await;
    let catalog = tool_result_body(&reply);
    assert_eq!(reply.header.corr, corr);
    assert!(catalog["tools"].is_array(), "{catalog}");
}

async fn send_at(stream: &mut tokio::net::TcpStream, channel: u16, corr: u64, body: Value) {
    send_frame(
        stream,
        Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            channel,
            1,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
    )
    .await;
}

#[test]
fn personal_trial_two_writes_from_one_step_can_ask_before_either_is_allowed() {
    run_subc_bridge_test(
        "personal_trial_two_writes_from_one_step_can_ask_before_either_is_allowed",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let (first, second) = (root1.join("first.txt"), root1.join("second.txt"));
            for (index, earlier, path) in
                [(0, json!([]), "first.txt"), (1, json!([0]), "second.txt")]
            {
                send_envelope(&mut stream, 480 + index, json!({
                "name":"write", "arguments":{"path":path,"content":"allowed\n"}, "preset":"head",
                "call_key":format!("step-{index}"),
                "step":{"message_id":"one-step", "index":index, "earlier":earlier,"done":[]},
            })).await;
            }
            let first_ask = question(&mut stream).await;
            let second_ask = tokio::time::timeout(Duration::from_secs(1), question(&mut stream))
                .await
                .expect("the second question cannot wait for the first answer");
            assert_ne!(first_ask.1["in_reply_to"], second_ask.1["in_reply_to"]);
            for ask in [&first_ask.1, &second_ask.1] {
                let step = ask["in_reply_to"].as_u64().unwrap() - 480;
                assert_eq!(ask["call_key"], format!("step-{step}"));
            }
            assert!(!first.exists() && !second.exists());
            let third = root1.join("third.txt");
            send(
                &mut stream,
                482,
                "write",
                json!({"path":"third.txt","content":"independent\n"}),
                None,
            )
            .await;
            let (reverse, ask) = question(&mut stream).await;
            assert_eq!(ask["in_reply_to"], 482);
            allow(&mut stream, reverse).await;
            assert!(!tool_result_is_error(&terminal(&mut stream, 482).await));
            assert_eq!(std::fs::read_to_string(third).unwrap(), "independent\n");
            assert!(!first.exists() && !second.exists());
            for (reverse, ask) in [second_ask, first_ask] {
                allow(&mut stream, reverse).await;
                assert!(!tool_result_is_error(
                    &terminal(&mut stream, ask["in_reply_to"].as_u64().unwrap()).await
                ));
            }
            assert!(first.is_file() && second.is_file());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

async fn question(stream: &mut tokio::net::TcpStream) -> (u64, Value) {
    question_at(stream, CH).await
}

async fn question_at(stream: &mut tokio::net::TcpStream, channel: u16) -> (u64, Value) {
    let frame = read_frame_timeout(stream, "personal permission question").await;
    decode_question(frame, channel)
}

fn decode_question(frame: Frame, channel: u16) -> (u64, Value) {
    assert_eq!(
        frame.header.ty,
        FrameType::Request,
        "{:?}",
        String::from_utf8_lossy(&frame.body)
    );
    assert_eq!(frame.header.channel, channel);
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(body["method"], "elicitation/create");
    assert_eq!(body["params"]["mode"], "form");
    assert_eq!(
        body["params"]["requestedSchema"]["properties"]["decision"]["enum"],
        json!(["allow", "deny"])
    );
    (frame.header.corr, body["params"]["_meta"][META].clone())
}

pub(in crate::subc_bridge_test) async fn approved_tool(
    stream: &mut tokio::net::TcpStream,
    corr: u64,
    name: &str,
    args: Value,
) -> Frame {
    send(stream, corr, name, args, None).await;
    loop {
        let frame = read_frame_timeout(stream, "personal repeat tool reply").await;
        if frame.header.ty == FrameType::Request {
            let (ask_corr, question) = decode_question(frame, CH);
            assert_eq!(question["in_reply_to"], corr, "{question}");
            allow(stream, ask_corr).await;
        } else {
            assert_eq!(
                frame.header.ty,
                FrameType::Response,
                "{name} correlation {corr}: {}",
                String::from_utf8_lossy(&frame.body)
            );
            assert_eq!((frame.header.channel, frame.header.corr), (CH, corr));
            return frame;
        }
    }
}

fn answer(action: &str, outcome: &str, decision: &str) -> Value {
    json!({"result":{"action":action, "content":{"decision":decision},
        "_meta":{(META):{"version":1,"outcome":outcome}}}})
}

async fn allow(stream: &mut tokio::net::TcpStream, corr: u64) {
    send_bash_elicitation_reply(stream, CH, corr, answer("accept", "allowed", "allow")).await;
}

async fn terminal(stream: &mut tokio::net::TcpStream, corr: u64) -> Frame {
    let frame = read_frame_timeout(stream, "personal tool terminal").await;
    assert_eq!(
        frame.header.corr,
        corr,
        "{:?}",
        String::from_utf8_lossy(&frame.body)
    );
    assert!(matches!(
        frame.header.ty,
        FrameType::Response | FrameType::Error
    ));
    frame
}

#[test]
fn personal_trial_routes_read_outside_read_and_guarded_write() {
    run_subc_bridge_test(
        "personal_trial_routes_read_outside_read_and_guarded_write",
        Duration::from_secs(60),
        |input| async move {
            outside::set_outside(&input, "ask");
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let inside = root1.join("inside.txt");
            let outside = root1.parent().unwrap().join("outside.txt");
            std::fs::write(&inside, "inside before\n").unwrap();
            std::fs::write(&outside, "outside proof\n").unwrap();

            send(&mut stream, 411, "read", json!({"path":"inside.txt"}), None).await;
            let (first, ordinary) = question(&mut stream).await;
            assert_eq!(ordinary["patterns"], json!(["inside.txt"]));
            assert_eq!(ordinary["in_reply_to"], 411);
            assert_eq!(ordinary["call_key"], "personal-411");
            send(&mut stream, 412, "read", json!({"path":outside}), None).await;
            let (second, ordinary) = question(&mut stream).await;
            assert_ne!(first, second);
            assert_eq!(ordinary["permission"], "read");
            assert_eq!(ordinary["patterns"], outside_patterns(&outside));
            allow(&mut stream, second).await;
            let (third, external) = question(&mut stream).await;
            assert_eq!(external["permission"], "external_directory");
            let patterns = &external["patterns"];
            assert!(
                patterns == &outside_patterns(&outside)
                    || patterns == &json!([host_path(&outside.parent().unwrap().join("*"))]),
                "{external}"
            );
            assert_eq!(external["always"], external["patterns"]);
            assert_eq!(
                external["metadata"],
                json!({"filepath":outside,"parentDir":outside.parent()})
            );
            allow(&mut stream, first).await;
            assert!(tool_result_text(&terminal(&mut stream, 411).await).contains("inside before"));
            allow(&mut stream, third).await;
            assert!(tool_result_text(&terminal(&mut stream, 412).await).contains("outside proof"));

            send(&mut stream, 413, "edit", json!({"path":"inside.txt","edits":[{"oldString":"inside before","newString":"edited"}]}), None).await;
            let (ask, edit) = question(&mut stream).await;
            let diff = edit["metadata"]["diff"].as_str().unwrap();
            assert!(
                diff.contains("-inside before") && diff.contains("+edited"),
                "{diff}"
            );
            assert_eq!(edit["patterns"], json!(["inside.txt"]));
            allow(&mut stream, ask).await;
            let response = terminal(&mut stream, 413).await;
            assert!(
                !tool_result_is_error(&response),
                "{}",
                tool_result_text(&response)
            );
            assert_eq!(std::fs::read_to_string(&inside).unwrap(), "edited\n");

            send(
                &mut stream,
                414,
                "write",
                json!({"path":"inside.txt","content":"approved text\n"}),
                None,
            )
            .await;
            let (ask, edit) = question(&mut stream).await;
            assert!(edit["metadata"]["diff"]
                .as_str()
                .unwrap()
                .contains("+approved text"));
            std::fs::write(&inside, "changed while asking\n").unwrap();
            allow(&mut stream, ask).await;
            let (retry, edit) = question(&mut stream).await;
            assert_ne!(retry, ask);
            assert_eq!(edit["in_reply_to"], 414);
            let diff = edit["metadata"]["diff"].as_str().unwrap();
            assert!(diff.contains("-changed while asking") && diff.contains("+approved text"));
            assert_eq!(
                std::fs::read_to_string(&inside).unwrap(),
                "changed while asking\n"
            );
            allow(&mut stream, retry).await;
            assert!(!tool_result_is_error(&terminal(&mut stream, 414).await));
            assert_eq!(std::fs::read_to_string(&inside).unwrap(), "approved text\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

fn host_path(path: &Path) -> String {
    let path = path.to_str().unwrap();
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    }
}

fn outside_patterns(path: &Path) -> Value {
    // The pinned OpenCode file access helper uses slash-separated resources.
    // Keep the supplied spelling first, then the path actually opened if it
    // is a different spelling, not just a Windows namespace/case difference.
    let resolved = path.canonicalize().unwrap();
    let written = host_path(path);
    let resolved = if cfg!(windows) {
        resolved
            .to_str()
            .unwrap()
            .strip_prefix(r"\\?\")
            .unwrap()
            .replace('\\', "/")
    } else {
        host_path(&resolved)
    };
    if written == resolved || (cfg!(windows) && written.eq_ignore_ascii_case(&resolved)) {
        json!([written])
    } else {
        json!([written, resolved])
    }
}

#[test]
fn personal_trial_non_allow_replies_and_cancel_never_write() {
    run_subc_bridge_test(
        "personal_trial_non_allow_replies_and_cancel_never_write",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let path = root1.join("untouched.txt");
            for (index, (action, outcome, decision)) in [
                ("decline", "denied_by_rule", "deny"),
                ("decline", "rejected", "deny"),
                ("cancel", "cancelled", "deny"),
                ("cancel", "unavailable", "deny"),
                ("accept", "unrecognized", "allow"),
                ("accept", "allowed", "deny"),
            ]
            .into_iter()
            .enumerate()
            {
                let request = 420 + index as u64;
                send(
                    &mut stream,
                    request,
                    "write",
                    json!({"path":"untouched.txt", "content":"not approved"}),
                    None,
                )
                .await;
                let (corr, _) = question(&mut stream).await;
                send_bash_elicitation_reply(
                    &mut stream,
                    CH,
                    corr,
                    answer(action, outcome, decision),
                )
                .await;
                assert!(
                    tool_result_is_error(&terminal(&mut stream, request).await),
                    "{outcome}"
                );
                assert!(!path.exists(), "{outcome}");
            }

            send(
                &mut stream,
                430,
                "write",
                json!({"path":"untouched.txt", "content":"not approved"}),
                None,
            )
            .await;
            let (corr, _) = question(&mut stream).await;
            send_frame(
                &mut stream,
                Frame::build(
                    FrameType::Error,
                    Flags::new(false, Priority::Interactive, false),
                    CH,
                    1,
                    corr,
                    serde_json::to_vec(&json!({"code":"unavailable","message":"unavailable"}))
                        .unwrap(),
                )
                .unwrap(),
            )
            .await;
            assert!(tool_result_is_error(&terminal(&mut stream, 430).await));
            assert!(!path.exists());

            send(
                &mut stream,
                431,
                "write",
                json!({"path":"untouched.txt", "content":"not approved"}),
                None,
            )
            .await;
            let (corr, _) = question(&mut stream).await;
            send_request_cancel(&mut stream, CH, 431).await;
            let mut saw_cancel = false;
            let mut saw_terminal = false;
            for _ in 0..2 {
                let frame = read_frame_timeout(&mut stream, "cancel and tool terminal").await;
                match frame.header.ty {
                    FrameType::Cancel => {
                        assert_eq!(frame.header.corr, corr);
                        saw_cancel = true;
                    }
                    FrameType::Response | FrameType::Error => {
                        assert_eq!(frame.header.corr, 431);
                        saw_terminal = true;
                    }
                    _ => panic!("unexpected frame: {:?}", frame.header.ty),
                }
            }
            assert!(saw_cancel && saw_terminal);
            allow(&mut stream, corr).await;
            assert!(!path.exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, roots| {
            assert!(!roots.root1.path().join("untouched.txt").exists());
        },
    );
}

#[cfg(unix)]
#[test]
fn personal_trial_bash_permission_wait_does_not_consume_command_or_reply_time() {
    run_subc_bridge_test(
        "personal_trial_bash_permission_wait_does_not_consume_command_or_reply_time",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let path = root1.join("command-proof.txt");
            send(
                &mut stream,
                440,
                "bash",
                json!({"command":"echo denied > command-proof.txt"}),
                None,
            )
            .await;
            let (corr, ask) = question(&mut stream).await;
            assert_eq!(ask["permission"], "shell");
            assert_eq!(ask["in_reply_to"], 440);
            assert!(
                ask["always"].as_array().unwrap().contains(&json!("echo *")),
                "{ask}"
            );
            send_bash_elicitation_reply(
                &mut stream,
                CH,
                corr,
                answer("decline", "denied_by_rule", "deny"),
            )
            .await;
            assert!(tool_result_is_error(&terminal(&mut stream, 440).await));
            assert!(!path.exists());

            send(
                &mut stream,
                441,
                "bash",
                json!({"command":"echo allowed > command-proof.txt", "timeout":1500}),
                Some(Duration::from_secs(3)),
            )
            .await;
            let (corr, ask) = question(&mut stream).await;
            assert_eq!(ask["permission"], "shell");
            tokio::time::sleep(Duration::from_millis(3300)).await;
            assert!(!path.exists());
            allow(&mut stream, corr).await;
            let response = terminal(&mut stream, 441).await;
            assert!(
                !tool_result_is_error(&response),
                "{}",
                tool_result_text(&response)
            );
            assert_eq!(std::fs::read_to_string(path).unwrap().trim(), "allowed");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_route_lost_before_yes_withdraws_question() {
    run_subc_bridge_test(
        "personal_trial_route_lost_before_yes_withdraws_question",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            send(
                &mut stream,
                450,
                "write",
                json!({"path":"no-write.txt","content":"not approved"}),
                None,
            )
            .await;
            let (corr, _) = question(&mut stream).await;
            send_route_goodbye(&mut stream, CH, 451).await;
            let frame = read_frame_timeout(&mut stream, "route withdrawal").await;
            assert_eq!(frame.header.ty, FrameType::Cancel);
            assert_eq!(frame.header.corr, corr);
            allow(&mut stream, corr).await;
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, roots| {
            assert!(!roots.root1.path().join("no-write.txt").exists());
        },
    );
}

#[test]
fn personal_trial_route_lost_after_yes_keeps_the_keyed_result() {
    run_subc_bridge_test(
        "personal_trial_route_lost_after_yes_keeps_the_keyed_result",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream,
                root1,
                executor,
                ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            send(
                &mut stream,
                460,
                "write",
                json!({"path":"approved.txt","content":"approved\n"}),
                None,
            )
            .await;
            let (corr, _) = question(&mut stream).await;
            let (entered, waiting_for_release) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let _held = executor.submit_async(
                ProjectRootId::from_path(&root1).unwrap(),
                Lane::Mutating,
                "hold personal write".into(),
                Box::new(move |_| {
                    let _ = entered.send(());
                    let _ = released.recv_timeout(Duration::from_secs(10));
                    Response::success("hold personal write", json!({}))
                }),
            );
            waiting_for_release.await.unwrap();
            allow(&mut stream, corr).await;
            send_route_goodbye(&mut stream, CH, 461).await;
            send_frame(
                &mut stream,
                Frame::build(FrameType::Ping, control_flags(), 0, 0, 463, Vec::new()).unwrap(),
            )
            .await;
            let closed = read_frame_timeout(&mut stream, "route close barrier").await;
            assert_eq!(
                (closed.header.ty, closed.header.corr),
                (FrameType::Pong, 463)
            );
            assert!(!root1.join("approved.txt").exists());
            release.send(()).unwrap();
            bind_at(&mut stream, &root1, CH + 1, 462).await;
            let entry = tokio::time::timeout(Duration::from_secs(8), async {
                for corr in 470.. {
                    send_tool_call(
                        &mut stream,
                        CH + 1,
                        corr,
                        "late_results",
                        json!({"since":null}),
                    )
                    .await;
                    let page = terminal(&mut stream, corr).await;
                    let page: Value = serde_json::from_slice(&page.body).unwrap();
                    let entries = page["entries"]
                        .as_array()
                        .unwrap_or_else(|| panic!("{page}"));
                    if let Some(entry) = entries
                        .iter()
                        .find(|item| item["call_key"] == "personal-460")
                    {
                        return entry.clone();
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                unreachable!()
            })
            .await
            .expect("approved call must remain retrievable by its original key");
            assert_eq!(entry["kind"], "result");
            assert!(
                entry["result"].is_object() && entry["result"]["isError"] != true,
                "{entry}"
            );
            assert_eq!(
                std::fs::read_to_string(root1.join("approved.txt")).unwrap(),
                "approved\n"
            );
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_trial_large_diff_keeps_a_utf8_prefix_and_marks_the_cut() {
    run_subc_bridge_test(
        "personal_trial_large_diff_keeps_a_utf8_prefix_and_marks_the_cut",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let file = root1.join("large.txt");
            let content = "é".repeat(140 * 1024);
            send(
                &mut stream,
                431,
                "write",
                json!({"path":"large.txt","content":content}),
                None,
            )
            .await;
            let (corr, question) = question(&mut stream).await;
            let diff = question["metadata"]["diff"]
                .as_str()
                .expect("approval must not omit the patch");
            assert!(
                diff.starts_with("Index: ") && diff.contains("\n--- ") && diff.contains("+ééé")
            );
            assert!(diff.ends_with("(diff truncated)"));
            assert!(((256 * 1024 - 1)..=(256 * 1024)).contains(&diff.len()));
            assert!(!file.exists());
            send_bash_elicitation_reply(
                &mut stream,
                CH,
                corr,
                answer("decline", "rejected", "deny"),
            )
            .await;
            assert!(tool_result_is_error(&terminal(&mut stream, 431).await));
            assert!(!file.exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}
