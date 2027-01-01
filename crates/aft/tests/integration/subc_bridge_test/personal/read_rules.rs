use super::*;

pub(super) fn rules(entries: &[(&str, &str)]) -> Value {
    json!({"version":1,"rules":entries.iter().map(|(resource, effect)| {
        json!({"resource":resource,"effect":effect})
    }).collect::<Vec<_>>()})
}

// On macOS deliberately bind through a folder link, not just whatever
// spelling the runner happens to choose for its temporary directory.
#[cfg(target_os = "macos")]
fn linked_read_rules_root(root: &Path) -> (tempfile::TempDir, std::path::PathBuf) {
    let owner = tempfile::tempdir().unwrap();
    let linked = owner.path().join("linked-project");
    std::os::unix::fs::symlink(root, &linked).unwrap();
    (owner, linked)
}

pub(super) async fn submit(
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

pub(super) async fn answers(
    stream: &mut tokio::net::TcpStream,
    expected: &[u64],
) -> (Vec<Frame>, Vec<Value>) {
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

fn dispatch_read_rules_probe(req: RawRequest, ctx: &AppContext) -> Response {
    match req.command.as_str() {
        "semantic_search" => aft::commands::semantic_search::handle_semantic_search(&req, ctx),
        "inspect" => aft::commands::inspect::handle_inspect_tool_call(&req, ctx),
        _ => real_configure_bridge_dispatch(req, ctx),
    }
}

#[cfg(target_os = "macos")]
#[test]
fn personal_read_rules_close_either_spelling_of_an_outside_file() {
    run_subc_bridge_test(
        "personal_read_rules_close_either_spelling_of_an_outside_file",
        Duration::from_secs(60),
        |input| async move {
            outside::set_outside(&input, "allow");
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            let named = temp.path().join("outside.txt");
            std::fs::write(&named, "outside marker").unwrap();
            let resolved = named.canonicalize().unwrap();
            assert!(named.starts_with("/tmp") && resolved.starts_with("/private/tmp"));
            bind(&mut stream, &root1).await;
            for (index, list) in [
                rules(&[("*", "allow"), ("/tmp/**", "deny")]),
                rules(&[("*", "allow"), ("/private/tmp/**", "deny")]),
                rules(&[("/tmp/**", "allow")]),
            ]
            .into_iter()
            .enumerate()
            {
                let id = 420 + index as u64;
                submit(
                    &mut stream,
                    CH,
                    id,
                    "grep",
                    json!({"pattern":"outside marker","path":named}),
                    Some(list),
                )
                .await;
                let (replies, asks) = answers(&mut stream, &[id]).await;
                let response = tool_result_body(&replies[0]);
                assert_eq!(response["isError"], true, "{response}");
                assert!(
                    !response.to_string().contains("outside marker"),
                    "{response}"
                );
                assert!(
                    asks.is_empty(),
                    "the closed file must not reach the host: {asks:?}"
                );
            }
            send(&mut stream, 423, "read", json!({"path":named}), None).await;
            let (id, ask) = question(&mut stream).await;
            assert_eq!(ask["patterns"], json!([named, resolved]));
            assert_eq!(ask["always"], ask["patterns"]);
            assert_eq!(ask["metadata"]["filepath"], json!(named));
            send_bash_elicitation_reply(
                &mut stream,
                CH,
                id,
                answer("decline", "denied_by_rule", "deny"),
            )
            .await;
            let frame = terminal(&mut stream, 423).await;
            assert!(tool_result_is_error(&frame));
            assert!(!tool_result_text(&frame).contains("outside marker"));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

pub(super) fn dispatch_only_deferred_probe(req: RawRequest, ctx: &AppContext) -> Response {
    match req.command.as_str() {
        "semantic_search" | "inspect" => Response::error(
            req.id,
            "sync_dispatch",
            "this fixture must use the deferred handler",
        ),
        _ => real_configure_bridge_dispatch(req, ctx),
    }
}

#[test]
fn personal_read_rules_survive_the_deferred_service_search_and_inspect() {
    run_subc_bridge_production_test_with_dispatch(
        "personal_read_rules_survive_the_deferred_service_search_and_inspect",
        Duration::from_secs(90),
        |input| async move {
            let FakeDaemonSession {
                mut stream,
                root1,
                executor,
                ..
            } = open_fake_daemon_session(input).await;
            let root = ProjectRootId::from_path(&root1).unwrap();
            let hold = aft_index::data_layer::runtime::hold_builds_for_test(root.as_path());
            std::fs::write(
                root1.join("open.rs"),
                "pub fn paired_probe() {}\n// TODO: open deferred rule probe\n",
            )
            .unwrap();
            std::fs::write(
                root1.join("closed.rs"),
                "pub fn paired_probe() {}\n// TODO: closed deferred rule probe\n",
            )
            .unwrap();
            bind_chat_configured(
                &mut stream,
                &root1,
                CH,
                410,
                "opencode",
                "head",
                "personal-test",
                json!({"indexes":{"trigram":true,"semantic":false,"callgraph":false}}),
            )
            .await;
            let actor = executor.actor_context(&root).unwrap();
            // A personal route can keep its first build idle until a caller
            // needs it. Put that build in flight while publication is held.
            let checkout = bound_text_checkout(&actor).await;
            checkout.request_refresh();
            assert!(
                aft::commands::semantic_search::first_text_index_wait_needed(&actor),
                "the initial text index must be cold (building: {}, text enabled: {})",
                checkout.first_text_building(),
                checkout.checkout().planes().text,
            );

            // Opening the project can wait for the index as well. Its wait has to
            // end first, or it would pass for the search's own.
            tokio::time::timeout(Duration::from_secs(30), async {
                while checkout.checkout().index_build_demanded_for_test() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("nobody may wait for the index before the search");

            let list = rules(&[("closed.rs", "deny")]);
            submit(
                &mut stream,
                CH,
                480,
                "search",
                json!({"query":"paired_probe"}),
                Some(list.clone()),
            )
            .await;
            // Let the first build publish only after the search has begun
            // waiting for it, so the ordinary ready-index path can't answer.
            tokio::time::timeout(Duration::from_secs(5), async {
                while !checkout.checkout().index_build_demanded_for_test() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the deferred search must wait for the first index build");
            drop(hold);
            let (replies, asks) = answers(&mut stream, &[480]).await;
            let text = tool_result_text(&replies[0]);
            assert!(
                !tool_result_is_error(&replies[0]),
                "{text}; questions to the host: {asks:?}"
            );
            assert!(
                text.contains("open.rs") && !text.contains("closed.rs"),
                "{text}"
            );
            assert!(text.contains("1 file left out by read rules."), "{text}");

            submit(
                &mut stream,
                CH,
                481,
                "inspect",
                json!({"scope":[".","open.rs"],"sections":["todos"]}),
                Some(list),
            )
            .await;
            let (replies, asks) = answers(&mut stream, &[481]).await;
            assert!(asks.iter().any(|ask| ask["permission"] == "read" && ask["patterns"] == json!(["open.rs"])), "{asks:?}");
            let text = tool_result_text(&replies[0]);
            assert!(!tool_result_is_error(&replies[0]), "{text}");
            // Scoped inventory is available even when a cold TODO scan has
            // not published. It must not count the denied file in either case.
            assert!(text.contains("scope: 2 roots, 1 file\n"), "{text}");
            assert!(
                !text.contains("closed.rs") && !text.contains("closed deferred rule probe"),
                "{text}"
            );
            assert!(text.contains("1 file left out by read rules."), "{text}");
            submit(
                &mut stream,
                CH,
                482,
                "inspect",
                json!({"scope":[".","open.rs"],"sections":["todos"]}),
                None,
            )
            .await;
            let (replies, _) = answers(&mut stream, &[482]).await;
            let control = tool_result_text(&replies[0]);
            assert!(!tool_result_is_error(&replies[0]), "{control}");
            assert!(control.contains("scope: 2 roots, 2 files\n"), "{control}");
            assert!(!control.contains("left out by read rules"), "{control}");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        dispatch_only_deferred_probe,
    );
}

#[test]
fn personal_read_rules_isolate_two_callers_of_the_same_project() {
    run_subc_bridge_production_test_with_dispatch(
        "personal_read_rules_isolate_two_callers_of_the_same_project",
        Duration::from_secs(90),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            #[cfg(target_os = "macos")]
            let (_link, root1) = linked_read_rules_root(&root1);
            let indexed = json!({"indexes":{"trigram":true,"semantic":false,"callgraph":true}});
            std::fs::create_dir(root1.join("vault")).unwrap();
            std::fs::write(root1.join("open.ts"), "export function openReadRule() {}\nopenReadRule();\n// TODO: open read-rule-marker\n").unwrap();
            std::fs::write(root1.join("vault/hidden.ts"), "import { openReadRule } from '../open';\nexport function hiddenReadRule() { openReadRule(); }\n// TODO: hidden read-rule-marker\n").unwrap();
            std::fs::write(
                root1.join("vault/example.ts"),
                "openReadRule();\n// read-rule-marker\n",
            )
            .unwrap();
            bind_chat_configured(
                &mut stream,
                &root1,
                CH,
                410,
                "opencode",
                "head",
                "personal-test",
                indexed.clone(),
            )
            .await;
            bind_chat_configured(
                &mut stream,
                &root1,
                CH + 1,
                411,
                "opencode",
                "head",
                "other-personal-session",
                indexed,
            )
            .await;
            let mut failed = Vec::new();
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
            let filtered = tool_result_body(&replies[0]);
            let open = tool_result_body(&replies[1]);
            let text = tool_result_text(&replies[0]);
            if filtered["isError"] != false || !filtered.to_string().contains(allowed)
                || filtered.to_string().contains(hidden) || !open.to_string().contains(hidden)
                || !text.contains(" left out by read rules.") || filtered.get("structuredContent").is_some()
                || asks.iter().any(|ask| ask["in_reply_to"] == id && ask.to_string().contains("hidden.ts"))
            {
                failed.push(format!("{name}: filtered {filtered}; open {open}; asks {asks:?}"));
            }
        }
            assert!(failed.is_empty(), "{}", failed.join("\n"));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        dispatch_read_rules_probe,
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
            let mut plain_text = None;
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
                assert!(body.get("structuredContent").is_none());
                let text = tool_result_text(&replies[0]);
                if corr == 442 {
                    assert!(text.contains("files that they close may be in this result."));
                } else if corr == 441 {
                    assert_eq!(plain_text.as_deref(), Some(text.as_str()));
                } else {
                    plain_text = Some(text);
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
            assert!(tool_result_text(&replies[0]).contains("2 files left out by read rules; you can read 1 of them by name, after the person agrees."));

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
            #[cfg(target_os = "macos")]
            let (_link, root1) = linked_read_rules_root(&root1);
            for name in ["open-first", "filtered-first"] {
                std::fs::write(
                    root1.join(format!("entry-{name}.ts")),
                    format!("export {{ readRuleTarget }} from './protected-{name}';\n"),
                )
                .unwrap();
                std::fs::write(
                    root1.join(format!("protected-{name}.ts")),
                    "export function readRuleTarget() { return 'CLOSED_ZOOM_BODY'; }\n",
                )
                .unwrap();
            }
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
            for (index, (name, filtered_first)) in [("open-first", false), ("filtered-first", true)]
                .into_iter()
                .enumerate()
            {
                let target = format!("entry-{name}.ts");
                let closed = format!("protected-{name}.ts");
                let args = json!({"batch":[{"target":target,"symbols":"readRuleTarget"}]});
                for (offset, filtered) in [filtered_first, !filtered_first].into_iter().enumerate()
                {
                    let corr = 470 + (index as u64) * 2 + offset as u64;
                    submit(
                        &mut stream,
                        CH,
                        corr,
                        "zoom",
                        args.clone(),
                        filtered.then(|| list.clone()),
                    )
                    .await;
                    let (replies, asks) = answers(&mut stream, &[corr]).await;
                    let result = tool_result_body(&replies[0]).to_string();
                    assert_eq!(result.contains("CLOSED_ZOOM_BODY"), !filtered, "{result}");
                    if filtered {
                        assert!(!result.contains(&closed), "{result}");
                        assert!(
                            asks.iter().all(|ask| !ask.to_string().contains(&closed)),
                            "{asks:?}"
                        );
                    }
                }
            }
            submit(&mut stream, CH, 474, "conflicts", json!({}), None).await;
            let (replies, _) = answers(&mut stream, &[474]).await;
            assert_hidden_after_conflict_control(&replies[0], false);
            submit(&mut stream, CH, 475, "conflicts", json!({}), Some(list)).await;
            let (replies, _) = answers(&mut stream, &[475]).await;
            assert_hidden_after_conflict_control(&replies[0], true);
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

fn assert_hidden_after_conflict_control(frame: &Frame, filtered: bool) {
    let text = tool_result_text(frame);
    assert!(text.contains("open-conflict.txt"), "{text}");
    assert_eq!(text.contains("protected-conflict.txt"), !filtered, "{text}");
    assert_eq!(text.contains("left out by read rules"), filtered, "{text}");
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
