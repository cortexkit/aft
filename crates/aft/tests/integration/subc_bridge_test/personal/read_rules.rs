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
            let text = tool_result_text(&replies[0]);
            assert!(text.contains(" left out by read rules."), "{name}: {text}");
            assert!(tool_result_body(&replies[0]).get("structuredContent").is_none());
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
            bind_chat_mode(
                &mut stream,
                &root1,
                CH,
                410,
                "opencode",
                "head",
                "personal-test",
                Some(subc_protocol::call_mode::CallMode::Codemode),
            )
            .await;
            bind_route1(&mut stream, &root1).await;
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
            send_frame(&mut stream, Frame::build(
                FrameType::Request, Flags::new(false, Priority::Interactive, false), 1, 1, 443,
                serde_json::to_vec(&json!({"name":"grep","arguments":{"pattern":"needle"},"read_rules":rules(&[("*", "deny")])})).unwrap(),
            ).unwrap()).await;
            let frame = terminal(&mut stream, 443).await;
            assert_eq!(frame.header.ty, FrameType::Error);
            let body = tool_result_body(&frame);
            assert_eq!(body["detail"]["field"], "read_rules", "{body}");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_read_rules_glob_lists_ask_but_grep_does_not_read_it() {
    run_subc_bridge_test(
        "personal_read_rules_glob_lists_ask_but_grep_does_not_read_it",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            for file in ["ask.txt", "denied.txt", "example.txt"] {
                std::fs::write(root1.join(file), "shared rule needle\n").unwrap();
            }
            let list = rules(&[
                ("*.txt", "deny"),
                ("ask.txt", "ask"),
                ("example.txt", "allow"),
            ]);
            submit(
                &mut stream,
                CH,
                450,
                "grep",
                json!({"pattern":"shared rule needle"}),
                Some(list.clone()),
            )
            .await;
            let (replies, asks) = answers(&mut stream, &[450]).await;
            let reply = tool_result_body(&replies[0]);
            assert!(
                asks.iter().all(|ask| ask["permission"] != "read"),
                "{asks:?}"
            );
            assert!(reply.to_string().contains("example.txt"), "{reply}");
            assert!(
                !reply.to_string().contains("ask.txt") && !reply.to_string().contains("denied.txt"),
                "{reply}"
            );
            assert!(tool_result_text(&replies[0]).contains("2 files left out by read rules; 1 of them can be read by its name, after the person agrees."));

            submit(
                &mut stream,
                CH,
                451,
                "glob",
                json!({"pattern":"*.txt"}),
                Some(list.clone()),
            )
            .await;
            let (replies, _) = answers(&mut stream, &[451]).await;
            let reply = tool_result_body(&replies[0]);
            assert!(
                reply.to_string().contains("ask.txt") && !reply.to_string().contains("denied.txt"),
                "{reply}"
            );
            assert!(tool_result_text(&replies[0]).contains("1 file left out by read rules."));

            submit(
                &mut stream,
                CH,
                452,
                "grep",
                json!({"path":"ask.txt","pattern":"shared rule needle"}),
                Some(list),
            )
            .await;
            let frame = terminal(&mut stream, 452).await;
            assert!(tool_result_is_error(&frame));
            assert!(!tool_result_body(&frame).to_string().contains("ask.txt"));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_read_rules_outline_asks_only_about_rendered_ask_sources() {
    run_subc_bridge_test(
        "personal_read_rules_outline_asks_only_about_rendered_ask_sources",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            let sources = root1.join("sources");
            std::fs::create_dir(&sources).unwrap();
            for (name, symbol) in [
                ("ask", "readRuleAsk"),
                ("excluded", "readRuleDenied"),
                ("open", "readRuleOpen"),
            ] {
                std::fs::write(
                    sources.join(format!("{name}.ts")),
                    format!("export function {symbol}() {{}}\n"),
                )
                .unwrap();
            }
            bind(&mut stream, &root1).await;
            submit(
                &mut stream,
                CH,
                460,
                "outline",
                json!({"target":"sources"}),
                Some(rules(&[
                    ("sources/ask.ts", "ask"),
                    ("sources/excluded.ts", "deny"),
                ])),
            )
            .await;
            let (corr, ask) = question(&mut stream).await;
            assert_eq!(ask["patterns"], json!(["sources/ask.ts"]));
            assert_eq!(ask["permission"], "read");
            allow(&mut stream, corr).await;
            let frame = terminal(&mut stream, 460).await;
            let body = tool_result_body(&frame);
            assert_eq!(body["isError"], false, "{body}");
            let text = tool_result_text(&frame);
            assert!(
                text.contains("readRuleAsk") && text.contains("readRuleOpen"),
                "{text}"
            );
            assert!(
                !body.to_string().contains("readRuleDenied")
                    && !body.to_string().contains("excluded.ts"),
                "{body}"
            );
            assert!(text.contains("1 file left out by read rules."), "{text}");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_read_rules_keep_the_rest_of_a_named_batch() {
    run_subc_bridge_test(
        "personal_read_rules_keep_the_rest_of_a_named_batch",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            std::fs::write(
                root1.join("batch-open.ts"),
                "export function openBatchResult() {}\n",
            )
            .unwrap();
            std::fs::write(
                root1.join("batch-hidden.ts"),
                "export function hiddenBatchResult() {}\n",
            )
            .unwrap();
            bind(&mut stream, &root1).await;
            submit(
                &mut stream,
                CH,
                465,
                "outline",
                json!({"target":["batch-hidden.ts","batch-open.ts"]}),
                Some(rules(&[("batch-hidden.ts", "deny")])),
            )
            .await;
            for expected in ["batch-hidden.ts", "batch-open.ts"] {
                let (corr, ask) = question(&mut stream).await;
                assert_eq!(ask["patterns"], json!([expected]));
                if expected == "batch-hidden.ts" {
                    send_bash_elicitation_reply(
                        &mut stream,
                        CH,
                        corr,
                        answer("decline", "denied_by_rule", "deny"),
                    )
                    .await;
                } else {
                    allow(&mut stream, corr).await;
                }
            }
            let frame = terminal(&mut stream, 465).await;
            let body = tool_result_body(&frame);
            assert_eq!(body["isError"], false, "{body}");
            assert!(tool_result_text(&frame).contains("openBatchResult"));
            assert!(!body.to_string().contains("hiddenBatchResult"), "{body}");
            assert!(tool_result_text(&frame).contains("1 file left out by read rules."));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_read_rules_hide_zoom_sources_and_conflicted_files() {
    run_subc_bridge_test(
        "personal_read_rules_hide_zoom_sources_and_conflicted_files",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            std::fs::write(
                root1.join("entry.ts"),
                "export { readRuleTarget } from './protected';\n",
            )
            .unwrap();
            std::fs::write(
                root1.join("protected.ts"),
                "export function readRuleTarget() { return 'CLOSED_ZOOM_BODY'; }\n",
            )
            .unwrap();
            for file in ["open-conflict.txt", "protected-conflict.txt"] {
                std::fs::write(
                    root1.join(file),
                    "<<<<<<< ours\nours\n=======\ntheirs\n>>>>>>> theirs\n",
                )
                .unwrap();
            }
            for args in [&["init", "--quiet"][..], &["add", "--all"]] {
                assert!(std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root1)
                    .status()
                    .unwrap()
                    .success());
            }
            bind(&mut stream, &root1).await;
            let list = rules(&[("protected*", "deny")]);
            for (index, (tool, args, closed, control)) in [
                (
                    "zoom",
                    json!({"batch":[{"target":"entry.ts","symbols":"readRuleTarget"}]}),
                    "protected.ts",
                    "CLOSED_ZOOM_BODY",
                ),
                (
                    "conflicts",
                    json!({}),
                    "protected-conflict.txt",
                    "open-conflict.txt",
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let corr = 470 + (index as u64) * 2;
                submit(&mut stream, CH, corr, tool, args.clone(), None).await;
                let (replies, _) = answers(&mut stream, &[corr]).await;
                let original = tool_result_body(&replies[0]).to_string();
                assert!(
                    original.contains(control) && (tool == "zoom" || original.contains(closed)),
                    "{original}"
                );
                submit(&mut stream, CH, corr + 1, tool, args, Some(list.clone())).await;
                let (replies, asks) = answers(&mut stream, &[corr + 1]).await;
                let filtered = tool_result_body(&replies[0]).to_string();
                assert!(!filtered.contains(closed), "{filtered}");
                assert!(!filtered.contains("CLOSED_ZOOM_BODY"), "{filtered}");
                assert!(
                    asks.iter().all(|ask| !ask.to_string().contains(closed)),
                    "{asks:?}"
                );
                if tool == "conflicts" {
                    assert!(filtered.contains(control), "{filtered}");
                }
            }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
#[ignore = "manual search timing measurement; no timing assertions"]
fn measure_personal_read_rules_search_cost() {
    run_subc_bridge_test(
        "measure_personal_read_rules_search_cost",
        Duration::from_secs(180),
        |input| async move {
            use std::time::Instant;
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            for directory in 0..20 {
                let folder = root1.join(format!("src-{directory}"));
                std::fs::create_dir(&folder).unwrap();
                for file in 0..1000 {
                    std::fs::write(
                        folder.join(format!("note-{file}.txt")),
                        if file == 0 {
                            "timing probe result\n"
                        } else {
                            "ordinary text\n"
                        },
                    )
                    .unwrap();
                }
            }
            bind(&mut stream, &root1).await;
            let list = json!({"version":1,"rules":(0..200).map(|i| json!({"resource":format!("src-{}/private-{i}*.txt", i % 20),"effect":"deny"})).collect::<Vec<_>>()});
            let mut baseline = Vec::new();
            let mut filtered = Vec::new();
            let baseline_only =
                std::env::var_os("AFT_TEST_READ_RULES_TIMING_BASELINE_ONLY").is_some();
            // Alternate the order to avoid giving either case all the warm runs.
            for i in 0..6 {
                let mut replies = Vec::new();
                for j in 0..2 {
                    let with_rules = (i + j) % 2 == 1;
                    if baseline_only && with_rules {
                        continue;
                    }
                    let pattern = format!("timing probe resul[t]|absent probe {i}");
                    let corr = 500 + i * 2 + j;
                    let start = Instant::now();
                    submit(
                        &mut stream,
                        CH,
                        corr,
                        "grep",
                        json!({"pattern":pattern}),
                        with_rules.then(|| list.clone()),
                    )
                    .await;
                    let (frames, _) = answers(&mut stream, &[corr]).await;
                    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                    assert!(
                        !tool_result_is_error(&frames[0]),
                        "{}",
                        tool_result_text(&frames[0])
                    );
                    replies.push(tool_result_text(&frames[0]));
                    if i > 0 {
                        if with_rules {
                            filtered.push(elapsed);
                        } else {
                            baseline.push(elapsed);
                        }
                    }
                }
                if !baseline_only {
                    assert_eq!(replies[0], replies[1]);
                }
                assert!(replies[0].contains("note-0.txt"));
            }
            baseline.sort_by(f64::total_cmp);
            filtered.sort_by(f64::total_cmp);
            if baseline_only {
                eprintln!(
                    "20,000 files, without member: {baseline:?} ms; median {:.2} ms",
                    baseline[2]
                );
            } else {
                eprintln!("20,000 files, 200 rules: baseline {baseline:?} ms; filtered {filtered:?} ms; median ratio {:.3}", filtered[2] / baseline[2]);
            }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}
