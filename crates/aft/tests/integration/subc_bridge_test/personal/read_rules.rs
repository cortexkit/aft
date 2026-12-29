use super::*;

fn rules(entries: &[(&str, &str)]) -> Value {
    json!({"version":1,"rules":entries.iter().map(|(resource, effect)| {
        json!({"resource":resource,"effect":effect})
    }).collect::<Vec<_>>()})
}

async fn submit(
    stream: &mut tokio::net::TcpStream,
    channel: u16,
    corr: u64,
    tool: &str,
    arguments: Value,
    read_rules: Option<Value>,
) {
    let mut body = json!({"op":"tool.call","name":tool,"arguments":arguments,
        "preset":"head","call_key":format!("read-rules-{corr}")});
    if let Some(read_rules) = read_rules {
        body["read_rules"] = read_rules;
    }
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

async fn answers(stream: &mut tokio::net::TcpStream, expected: &[u64]) -> (Vec<Frame>, Vec<Value>) {
    let mut replies = Vec::new();
    let mut asks = Vec::new();
    for _ in 0..64 {
        let frame = read_frame_timeout(stream, "tool with read rules").await;
        if frame.header.ty == FrameType::Request {
            let body = tool_result_body(&frame);
            assert_eq!(body["method"], "elicitation/create", "{body}");
            asks.push(body["params"]["_meta"][META].clone());
            send_bash_elicitation_reply(
                stream,
                frame.header.channel,
                frame.header.corr,
                answer("accept", "allowed", "allow"),
            )
            .await;
        } else if matches!(frame.header.ty, FrameType::Response | FrameType::Error) {
            assert!(expected.contains(&frame.header.corr), "{frame:?}");
            replies.push(frame);
            if replies.len() == expected.len() {
                replies.sort_by_key(|frame| frame.header.corr);
                return (replies, asks);
            }
        }
    }
    panic!("the calls did not finish");
}

fn assert_hidden(filtered: &Frame, open: &Frame, hidden: &str, allowed: &str) {
    let filtered = tool_result_body(filtered);
    let open = tool_result_body(open);
    assert_eq!(filtered["isError"], false, "{filtered}");
    assert!(filtered.to_string().contains(allowed), "{filtered}");
    assert!(!filtered.to_string().contains(hidden), "{filtered}");
    assert!(open.to_string().contains(hidden), "{open}");
}

#[test]
fn personal_read_rules_isolate_two_callers_of_the_same_project() {
    run_subc_bridge_test(
        "personal_read_rules_isolate_two_callers_of_the_same_project",
        Duration::from_secs(90),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            bind_chat(
                &mut stream,
                &root1,
                CH + 1,
                411,
                "opencode",
                "head",
                "other-personal-session",
            )
            .await;
            std::fs::create_dir(root1.join("vault")).unwrap();
            std::fs::write(root1.join("open.ts"), "export function openReadRule() {}\nopenReadRule();\n// TODO: open read-rule-marker\n").unwrap();
            std::fs::write(root1.join("vault/hidden.ts"), "import { openReadRule } from '../open';\nexport function hiddenReadRule() { openReadRule(); }\n// TODO: hidden read-rule-marker\n").unwrap();
            std::fs::write(
                root1.join("vault/example.ts"),
                "openReadRule();\n// read-rule-marker\n",
            )
            .unwrap();
            for (i, (name, args, hidden, allowed)) in [
            ("grep", json!({"pattern":"read-rule-marker"}), "hidden.ts", "example.ts"),
            ("grep", json!({"pattern":"read-rule-marker","path":"."}), "hidden.ts", "example.ts"),
            ("glob", json!({"pattern":"**/*.ts"}), "hidden.ts", "example.ts"),
            ("search", json!({"pattern":"read-rule-marker"}), "hidden.ts", "example.ts"),
            ("outline", json!({"target":".","files":true}), "hidden.ts", "example.ts"),
            ("inspect", json!({"sections":["todos"]}), "hidden read-rule-marker", "open read-rule-marker"),
            ("ast_search", json!({"lang":"typescript","pattern":"openReadRule()"}), "hidden.ts", "example.ts"),
            ("ast_replace", json!({"lang":"typescript","pattern":"openReadRule()","rewrite":"openReadRule(1)","dryRun":true}), "hidden.ts", "example.ts"),
            ("callgraph", json!({"op":"callers","path":"open.ts","symbol":"openReadRule"}), "hiddenReadRule", "openReadRule"),
        ].into_iter().enumerate() {
            let id = 420 + 2 * i as u64;
            submit(&mut stream, CH, id, name, args.clone(), Some(rules(&[("vault/*", "deny"), ("vault/example.ts", "allow")]))).await;
            submit(&mut stream, CH + 1, id + 1, name, args, None).await;
            let (replies, asks) = answers(&mut stream, &[id, id + 1]).await;
            assert_hidden(&replies[0], &replies[1], hidden, allowed);
            assert_eq!(tool_result_body(&replies[0])["structuredContent"]["read_rules"], json!({"omitted":1,"ask":0}), "{}", tool_result_text(&replies[0]));
            assert!(asks.iter().all(|ask| ask["in_reply_to"] != id || !ask.to_string().contains("hidden.ts")), "{asks:?}");
        }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_read_rules_refuse_bad_members_and_disclose_unknown() {
    run_subc_bridge_test(
        "personal_read_rules_refuse_bad_members_and_disclose_unknown",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            std::fs::write(root1.join("opened.txt"), "unique rule test needle\n").unwrap();
            for (i, invalid) in [
                json!(null),
                json!({"version":2,"rules":[]}),
                json!({"version":1,"unknown":true,"rules":[]}),
                json!({"version":1,"rules":[{"resource":"*","effect":"sometimes"}]}),
                rules(&vec![("*", "deny"); 1025]),
                rules(&[(&"*".repeat(256 * 1024), "deny")]),
            ]
            .into_iter()
            .enumerate()
            {
                let corr = 430 + i as u64;
                submit(
                    &mut stream,
                    CH,
                    corr,
                    "grep",
                    json!({"pattern":"needle"}),
                    Some(invalid),
                )
                .await;
                let frame = terminal(&mut stream, corr).await;
                assert_eq!(frame.header.ty, FrameType::Error);
                let body = tool_result_body(&frame);
                assert_eq!(body["code"], "invalid_request", "{body}");
                assert_eq!(body["detail"]["field"], "read_rules", "{body}");
                assert!(body.to_string().contains("nothing was searched"), "{body}");
            }
            for (corr, member) in [
                (440, None),
                (
                    441,
                    Some(rules(&[
                        ("*", "allow"),
                        ("*.env", "ask"),
                        ("*.env.*", "ask"),
                        ("*.env.example", "allow"),
                    ])),
                ),
                (442, Some(json!({"version":1,"unknown":true}))),
            ] {
                submit(
                    &mut stream,
                    CH,
                    corr,
                    "grep",
                    json!({"pattern":"needle"}),
                    member,
                )
                .await;
                let (replies, _) = answers(&mut stream, &[corr]).await;
                let body = tool_result_body(&replies[0]);
                assert!(body.to_string().contains("opened.txt"), "{body}");
                if corr == 442 {
                    assert_eq!(body["structuredContent"]["read_rules"], "unknown", "{body}");
                    assert!(tool_result_text(&replies[0])
                        .contains("files that they close may be in this result."));
                } else {
                    assert!(
                        body["structuredContent"].get("read_rules").is_none(),
                        "{body}"
                    );
                }
            }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}
