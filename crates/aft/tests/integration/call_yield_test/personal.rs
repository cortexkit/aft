use super::*;

const CHANNEL: u16 = 1;

pub(crate) async fn bind_personal(
    stream: &mut tokio::net::TcpStream,
    root: &Path,
    channel: u16,
    harness: &str,
    session: &str,
) {
    let principal = Principal::Reserved {
        module_id: "thalamus-harness".into(),
    };
    let scope = serde_json::from_value(json!({
        "owner": principal, "ref": session, "scope_epoch": 1, "kind": "head",
        "owner_authorized": false,
        "attributes": {"personal": true}
    }))
    .unwrap();
    let consumer = [
        "asks_person/v1",
        "held-release/v1",
        YIELD_CONSUMER[0],
        YIELD_CONSUMER[1],
        YIELD_CONSUMER[2],
    ];
    bind_scoped(
        stream,
        root,
        channel,
        BindIdentity::new(harness, session),
        principal,
        &consumer,
        scope,
    )
    .await;
}

fn write_project(root: &Path, bash: Value, harnesses: Value) {
    write_config(root);
    let path = root.join(".cortexkit/aft.jsonc");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    doc["bash"] = bash;
    doc["harnesses"] = harnesses;
    std::fs::write(path, serde_json::to_vec(&doc).unwrap()).unwrap();
}

async fn shell_permission(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    channel: u16,
    corr: u64,
) -> u64 {
    let ask = inbox
        .take(stream, Duration::from_secs(10), "shell permission", |f| {
            f.header.channel == channel && f.header.ty == FrameType::Request
        })
        .await;
    assert_eq!(body(&ask)["method"], "elicitation/create");
    assert_eq!(
        body(&ask)["params"]["_meta"]["cortexkit/harness-permission"]["in_reply_to"],
        corr
    );
    ask.header.corr
}

async fn allow_shell(stream: &mut tokio::net::TcpStream, channel: u16, reverse: u64) {
    send_bash_elicitation_reply(
        stream,
        channel,
        reverse,
        json!({"result":{"action":"accept","content":{"decision":"allow"},
            "_meta":{"cortexkit/harness-permission":{"version":1,"outcome":"allowed"}}}}),
    )
    .await;
}

async fn wait_for_shell_start(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    channel: u16,
    corr: u64,
    pid_file: &Path,
    personal: bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "bash did not start on route {channel}"
        );
        inbox.collect_for(stream, Duration::from_millis(50)).await;
        while let Some(index) = inbox.frames.iter().position(|f| {
            f.header.channel == channel
                && ((personal && f.header.ty == FrameType::Request)
                    || (f.header.corr == corr
                        && matches!(f.header.ty, FrameType::Response | FrameType::Error)))
        }) {
            let frame = inbox.frames.remove(index);
            let received = body(&frame);
            assert_eq!(
                frame.header.ty,
                FrameType::Request,
                "bash on route {channel}: {received}"
            );
            assert_eq!(received["method"], "elicitation/create");
            assert_eq!(
                received["params"]["_meta"]["cortexkit/harness-permission"]["in_reply_to"],
                corr
            );
            allow_shell(stream, channel, frame.header.corr).await;
        }
    }
}

pub(crate) async fn hand_back_personal_bash(
    stream: &mut tokio::net::TcpStream,
    channel: u16,
    corr: u64,
    key: &str,
    arguments: Value,
    pid_file: &Path,
) -> Frame {
    let mut inbox = Inbox::default();
    call(stream, channel, corr, "bash", key, arguments).await;
    wait_for_shell_start(stream, &mut inbox, channel, corr, pid_file, true).await;
    let urgent = serde_json::to_vec(&yield_body(key, URGENT_NOTICE)).unwrap();
    request_handoff(stream, &mut inbox, channel, corr * 10, &urgent).await;
    inbox
        .reply(
            stream,
            channel,
            corr,
            Duration::from_secs(10),
            "urgent hand-back",
        )
        .await
}

async fn assert_setting_off(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    channel: u16,
    corr: u64,
    key: &str,
) {
    send_yield(stream, channel, corr, key).await;
    assert_eq!(
        answer(
            &inbox
                .reply(
                    stream,
                    channel,
                    corr,
                    Duration::from_secs(5),
                    "yield refusal"
                )
                .await,
        ),
        json!({"answer":"not_yieldable", "reason":"setting_off"})
    );
}

#[test]
fn setting_off_preserves_personal_bash_before_and_during_its_wait() {
    run_subc_bridge_test_with_dispatch(
        "personal-yield-off",
        Duration::from_secs(90),
        |input| async move {
            std::fs::write(
                &input.user_config_path,
                r#"{"bash":{"detach_on_user_message":true}}"#,
            )
            .unwrap();
            let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
            let root = daemon.root1.clone();
            write_project(&root, json!({"detach_on_user_message":false}), json!({}));
            let stream = &mut daemon.stream;
            bind_personal(stream, &root, CHANNEL, "opencode", SESSION).await;
            let mut inbox = Inbox::default();
            wait_for_ledger(stream, &mut inbox, CHANNEL, 900).await;
            let key = unique("personal-blocking");
            let (pid_file, release) = (root.join("bash.pid"), root.join("bash.release"));
            call(
                stream,
                CHANNEL,
                100,
                "bash",
                &key,
                json!({"description":"Wait for release", "wait":true,"timeout":60000,
                       "command":held_command(&pid_file, &release)}),
            )
            .await;
            let ask = shell_permission(stream, &mut inbox, CHANNEL, 100).await;
            // Permission has not been granted, so the command cannot be waiting yet.
            assert_setting_off(stream, &mut inbox, CHANNEL, 200, &key).await;
            assert!(!pid_file.exists());
            allow_shell(stream, CHANNEL, ask).await;
            let pid = read_pid(&pid_file).await;
            assert_setting_off(stream, &mut inbox, CHANNEL, 201, &key).await;
            assert!(alive(pid));
            inbox.collect_for(stream, Duration::from_millis(300)).await;
            assert!(!inbox.frames.iter().any(|f| f.header.corr == 100));

            std::fs::write(&release, "").unwrap();
            let result = inbox
                .reply(
                    stream,
                    CHANNEL,
                    100,
                    Duration::from_secs(10),
                    "real bash result",
                )
                .await;
            let text = result_text(&result);
            assert!(text.contains("released"), "{text}");
            assert!(!text.contains("Detached"), "{text}");
            send_yield(stream, CHANNEL, 202, &key).await;
            assert_eq!(
                answer(
                    &inbox
                        .reply(
                            stream,
                            CHANNEL,
                            202,
                            Duration::from_secs(5),
                            "finished call"
                        )
                        .await
                ),
                json!({"answer":"unknown_call"})
            );
            send_connection_goodbye(stream).await;
        },
        |_, _, _| {},
        yield_dispatch,
    );
}

#[test]
fn setting_off_preserves_a_personal_watch_even_after_a_runner_restart() {
    run_subc_bridge_test_with_dispatch(
        "personal-watch-yield-off",
        Duration::from_secs(90),
        |input| async move {
            let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
            let root = daemon.root1.clone();
            write_project(&root, json!({"detach_on_user_message":false}), json!({}));
            let stream = &mut daemon.stream;
            bind_personal(stream, &root, CHANNEL, "pi", SESSION).await;
            let mut inbox = Inbox::default();
            wait_for_ledger(stream, &mut inbox, CHANNEL, 900).await;
            let key = unique("personal-foreground");
            let (pid_file, release) = (root.join("watch.pid"), root.join("watch.release"));
            call(
                stream,
                CHANNEL,
                100,
                "bash",
                &key,
                json!({"description":"Run while watched", "timeout":60000,
                       "command":held_command(&pid_file, &release)}),
            )
            .await;
            let ask = shell_permission(stream, &mut inbox, CHANNEL, 100).await;
            allow_shell(stream, CHANNEL, ask).await;
            let pid = read_pid(&pid_file).await;
            assert_setting_off(stream, &mut inbox, CHANNEL, 200, &key).await;
            let urgent = serde_json::to_vec(&yield_body(&key, URGENT_NOTICE)).unwrap();
            request_handoff(stream, &mut inbox, CHANNEL, 201, &urgent).await;
            let handed_back = inbox
                .reply(
                    stream,
                    CHANNEL,
                    100,
                    Duration::from_secs(5),
                    "urgent handoff",
                )
                .await;
            let task = handed_back_task(&result_text(&handed_back));

            let watch = unique("personal-watch");
            call(
                stream,
                CHANNEL,
                300,
                "bash_watch",
                &watch,
                json!({"taskId":task,"timeoutMs":60000}),
            )
            .await;
            assert_setting_off(stream, &mut inbox, CHANNEL, 301, &watch).await;
            yield_restart_until_accepted(stream, &mut inbox, CHANNEL, 310, &watch).await;
            let held = inbox
                .reply(
                    stream,
                    CHANNEL,
                    300,
                    Duration::from_secs(5),
                    "restart-held watch",
                )
                .await;
            assert_eq!(body(&held)["held"]["yielded"], true);

            let fresh = 2;
            bind_personal(stream, &root, fresh, "pi", SESSION).await;
            assert_setting_off(stream, &mut inbox, fresh, 400, &watch).await;
            assert!(alive(pid));
            std::fs::write(&release, "").unwrap();
            let result = late_result(stream, &mut inbox, fresh, &watch).await;
            assert!(result.to_string().contains("released"), "{result}");
            send_connection_goodbye(stream).await;
        },
        |_, _, _| {},
        yield_dispatch,
    );
}

#[test]
fn person_message_yield_uses_the_bound_harness_and_ignores_managed_settings() {
    run_subc_bridge_test_with_dispatch(
        "personal-yield-harnesses",
        Duration::from_secs(90),
        |input| async move {
            // This in-process bridge runs in the test binary, which does not
            // implement the sandbox launcher subcommand.
            std::fs::write(
                &input.user_config_path,
                r#"{"sandbox":{"profile":{"head":"off"}}}"#,
            )
            .unwrap();
            let (mut daemon, _) = open_fake_daemon_session_with_ops(input, &[]).await;
            let stream = &mut daemon.stream;
            let (root, default_root) = (daemon.root1.clone(), daemon.root2.clone());
            write_project(
                &root,
                json!({"detach_on_user_message":false}),
                json!({
                    "opencode": {"bash":{"detach_on_user_message":true}},
                }),
            );
            write_project(
                &default_root,
                json!({}),
                json!({
                    "pi": {"bash":{"detach_on_user_message":false}},
                }),
            );
            bind_personal(stream, &root, 1, "opencode2", "open").await;
            bind_personal(stream, &default_root, 2, "pi", "pi").await;
            bind_personal(stream, &default_root, 3, "opencode", "default").await;
            bind_scoped(
                stream,
                &root,
                4,
                BindIdentity::new("pi", "managed"),
                Principal::Reserved {
                    module_id: "thalamus-harness".into(),
                },
                &YIELD_CONSUMER,
                head_stamp(),
            )
            .await;

            let mut inbox = Inbox::default();
            for (channel, root, allowed) in [
                (1, &root, true),
                (2, &default_root, false),
                (3, &default_root, true),
                (4, &root, true),
            ] {
                let base = u64::from(channel) * 1000;
                wait_for_ledger(stream, &mut inbox, channel, base).await;
                let key = unique("harness-bash");
                let (pid_file, release) = (
                    root.join(format!("{key}.pid")),
                    root.join(format!("{key}.release")),
                );
                call(
                    stream,
                    channel,
                    base + 100,
                    "bash",
                    &key,
                    json!({"description":"Wait in the bound harness", "wait":true,"timeout":60000,
                            "command":held_command(&pid_file, &release)}),
                )
                .await;
                wait_for_shell_start(
                    stream,
                    &mut inbox,
                    channel,
                    base + 100,
                    &pid_file,
                    channel != 4,
                )
                .await;
                if allowed {
                    let request = serde_json::to_vec(&yield_body(&key, PERSON_MESSAGE)).unwrap();
                    request_handoff(stream, &mut inbox, channel, base + 200, &request).await;
                    let reply = inbox
                        .reply(
                            stream,
                            channel,
                            base + 100,
                            Duration::from_secs(5),
                            "person-message handoff",
                        )
                        .await;
                    assert!(result_text(&reply).contains("Detached because a message arrived."));
                    send_yield(stream, channel, base + 201, &key).await;
                    assert_eq!(
                        answer(
                            &inbox
                                .reply(
                                    stream,
                                    channel,
                                    base + 201,
                                    Duration::from_secs(5),
                                    "repeated yield"
                                )
                                .await
                        ),
                        json!({"answer":"unknown_call"})
                    );
                    std::fs::write(&release, "").unwrap();
                } else {
                    assert_setting_off(stream, &mut inbox, channel, base + 200, &key).await;
                    std::fs::write(&release, "").unwrap();
                    let reply = inbox
                        .reply(
                            stream,
                            channel,
                            base + 100,
                            Duration::from_secs(10),
                            "uninterrupted bash result",
                        )
                        .await;
                    assert!(result_text(&reply).contains("released"));
                }
            }
            send_connection_goodbye(stream).await;
        },
        |_, _, _| {},
        yield_dispatch,
    );
}
