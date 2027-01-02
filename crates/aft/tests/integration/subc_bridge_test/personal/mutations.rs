use super::*;

pub(super) fn project_with_history() -> tempfile::TempDir {
    // History is disabled under system temp directories.
    let scratch = crate::test_helpers::cargo_manifest_dir().join("../../target/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    tempfile::tempdir_in(scratch.canonicalize().unwrap()).unwrap()
}

async fn pending(stream: &mut tokio::net::TcpStream, corr: u64, name: &str, args: Value) -> u64 {
    send(stream, corr, name, args, None).await;
    let (reverse, ask) = question(stream).await;
    assert_eq!(ask["in_reply_to"], corr, "{ask}");
    assert_eq!(ask["call_key"], format!("personal-{corr}"));
    reverse
}

async fn approve(stream: &mut tokio::net::TcpStream, corr: u64, name: &str, args: Value) {
    let result = approved_tool(stream, corr, name, args).await;
    assert!(
        !tool_result_is_error(&result),
        "{}",
        tool_result_text(&result)
    );
}

pub(super) async fn stop_pending(
    stream: &mut tokio::net::TcpStream,
    corr: u64,
    reverse: u64,
    answer_racing: bool,
) {
    send_envelope(
        stream,
        corr + 1,
        json!({
            "name":"tool.stop_session", "arguments":{"request_id":format!("stop-{corr}")},
        }),
    )
    .await;
    if answer_racing {
        allow(stream, reverse).await;
    }
    let (mut receipt, mut cancelled, mut withdrawn) = (false, false, false);
    while !(receipt && cancelled && withdrawn) {
        let frame =
            read_frame_timeout(stream, "stop receipt, cancellation and question withdrawal").await;
        assert_eq!(frame.header.channel, CH);
        if frame.header.corr == corr + 1 {
            assert!(!receipt);
            assert_eq!(frame.header.ty, FrameType::Response);
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(body["items"][0]["outcome"], "stopped", "{body}");
            receipt = true;
        } else if frame.header.corr == corr {
            assert!(!cancelled);
            assert_eq!(frame.header.ty, FrameType::Error);
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(body["code"], "not_started", "{body}");
            assert_eq!(body["detail"]["reason"], "cancelled", "{body}");
            cancelled = true;
        } else {
            assert!(!withdrawn);
            assert_eq!(frame.header.corr, reverse);
            assert_eq!(frame.header.ty, FrameType::Cancel);
            withdrawn = true;
        }
    }
}

#[test]
fn personal_stop_withdraws_an_unanswered_write() {
    run_subc_bridge_production_test(
        "personal_stop_withdraws_an_unanswered_write",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let args = json!({"path":"stopped.txt","content":"must not run\n"});
            let ask = pending(&mut stream, 411, "write", args).await;
            stop_pending(&mut stream, 411, ask, false).await;
            allow(&mut stream, ask).await;
            send_envelope(
                &mut stream,
                413,
                json!({
                    "name":"tool.stop_session", "arguments":{"request_id":"stop-411"},
                }),
            )
            .await;
            let replay = terminal(&mut stream, 413).await;
            let body: Value = serde_json::from_slice(&replay.body).unwrap();
            assert_eq!(body["items"][0]["outcome"], "stopped", "{body}");
            send_envelope(
                &mut stream,
                414,
                json!({
                    "name":"tool.stop_session", "arguments":{"request_id":"repeat-stop"},
                }),
            )
            .await;
            let reply = terminal(&mut stream, 414).await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(body["items"], json!([]), "{body}");
            send_envelope(
                &mut stream,
                415,
                json!({"name":"late_results","arguments":{"since":null}}),
            )
            .await;
            let page = terminal(&mut stream, 415).await;
            let body: Value = serde_json::from_slice(&page.body).unwrap();
            let entries: Vec<_> = body["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry["call_key"] == "personal-411")
                .collect();
            assert_eq!(entries.len(), 1, "{body}");
            assert_eq!(entries[0]["kind"], "not_started", "{body}");
            assert!(!root1.join("stopped.txt").exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_stop_beats_a_queued_answer_for_delete_move_undo_and_restore() {
    run_subc_bridge_production_test_with_dispatch(
        "personal_stop_beats_a_queued_answer_for_delete_move_undo_and_restore",
        Duration::from_secs(60),
        |input| async move {
            std::fs::write(&input.user_config_path, r#"{"disabled_tools":[]}"#).unwrap();
            let FakeDaemonSession { mut stream, .. } = open_fake_daemon_session(input).await;
            let root = project_with_history();
            let path = root.path().join("draft.txt");
            std::fs::write(&path, "original\n").unwrap();
            bind(&mut stream, root.path()).await;
            approve(
                &mut stream,
                411,
                "safety",
                json!({"op":"checkpoint","name":"before","files":["draft.txt"]}),
            )
            .await;
            approve(
                &mut stream,
                412,
                "write",
                json!({"path":"draft.txt","content":"current\n"}),
            )
            .await;
            for (index, (tool, args)) in [
                ("delete", json!({"files":["draft.txt"]})),
                (
                    "move",
                    json!({"path":"draft.txt","destination":"moved.txt"}),
                ),
                ("safety", json!({"op":"undo"})),
                ("safety", json!({"op":"restore","name":"before"})),
            ]
            .into_iter()
            .enumerate()
            {
                let corr = 420 + index as u64 * 2;
                let ask = pending(&mut stream, corr, tool, args).await;
                stop_pending(&mut stream, corr, ask, true).await;
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    "current\n",
                    "{tool}"
                );
                assert!(!root.path().join("moved.txt").exists());
            }
            // Stopping the undo must not pop the backup.
            approve(&mut stream, 430, "safety", json!({"op":"undo"})).await;
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "original\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        dispatch_with_undo_preview,
    );
}

fn dispatch_with_undo_preview(req: RawRequest, ctx: &AppContext) -> Response {
    if req.command == "undo_preview" {
        aft::commands::undo::handle_undo_preview(&req, ctx)
    } else {
        bridge_dispatch(req, ctx)
    }
}

type CommitGate = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);
static COMMIT_GATE: std::sync::Mutex<Option<CommitGate>> = std::sync::Mutex::new(None);

fn pause_committed_write(req: RawRequest, ctx: &AppContext) -> Response {
    let pause = req.command == "write" && req.params["preview"] != true;
    let response = bridge_dispatch(req, ctx);
    if pause && response.success {
        let gate = COMMIT_GATE.lock().unwrap().take();
        if let Some((committed, release)) = gate {
            let _ = committed.send(());
            release.recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }
    response
}

#[test]
fn personal_stop_leaves_the_result_of_a_committed_write() {
    run_subc_bridge_production_test_with_dispatch(
        "personal_stop_leaves_the_result_of_a_committed_write",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let ask = pending(
                &mut stream,
                411,
                "write",
                json!({"path":"committed.txt","content":"keep it\n"}),
            )
            .await;
            let (committed, waiting) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            *COMMIT_GATE.lock().unwrap() = Some((committed, held));
            allow(&mut stream, ask).await;
            tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .unwrap()
                .unwrap();
            send_envelope(
                &mut stream,
                412,
                json!({
                    "name":"tool.stop_session", "arguments":{"request_id":"after-commit"},
                }),
            )
            .await;
            let receipt = terminal(&mut stream, 412).await;
            let body: Value = serde_json::from_slice(&receipt.body).unwrap();
            assert_eq!(body["items"][0]["outcome"], "could_not_stop", "{body}");
            release.send(()).unwrap();
            let reply = terminal(&mut stream, 411).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert_eq!(
                std::fs::read_to_string(root1.join("committed.txt")).unwrap(),
                "keep it\n"
            );
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        pause_committed_write,
    );
}

#[test]
fn personal_delete_asks_again_if_a_target_changed() {
    run_subc_bridge_production_test(
        "personal_delete_asks_again_if_a_target_changed",
        Duration::from_secs(60),
        |input| async move {
            std::fs::write(&input.user_config_path, r#"{"disabled_tools":[]}"#).unwrap();
            let FakeDaemonSession { mut stream, .. } = open_fake_daemon_session(input).await;
            let root = project_with_history();
            let first = root.path().join("first.txt");
            let second = root.path().join("second.txt");
            std::fs::write(&first, "first draft\n").unwrap();
            std::fs::write(&second, "old draft\n").unwrap();
            bind(&mut stream, root.path()).await;
            let ask = pending(
                &mut stream,
                411,
                "delete",
                json!({"files":["first.txt","second.txt"]}),
            )
            .await;
            std::fs::write(&second, "updated draft\n").unwrap();
            allow(&mut stream, ask).await;
            let (new, question) = question(&mut stream).await;
            assert_ne!(new, ask);
            assert_eq!(question["in_reply_to"], 411);
            assert_eq!(std::fs::read_to_string(&first).unwrap(), "first draft\n");
            assert_eq!(std::fs::read_to_string(&second).unwrap(), "updated draft\n");
            allow(&mut stream, new).await;
            let reply = terminal(&mut stream, 411).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert!(!first.exists() && !second.exists());
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_recursive_delete_checks_the_count_and_versions_at_each_answer() {
    run_subc_bridge_production_test(
        "personal_recursive_delete_checks_the_count_and_versions_at_each_answer",
        Duration::from_secs(60),
        |input| async move {
            std::fs::write(&input.user_config_path, r#"{"disabled_tools":[]}"#).unwrap();
            let FakeDaemonSession { mut stream, .. } = open_fake_daemon_session(input).await;
            let root = project_with_history();
            let folder = root.path().join("folder");
            std::fs::create_dir(&folder).unwrap();
            let file = folder.join("draft.txt");
            std::fs::write(&file, "first draft\n").unwrap();
            bind(&mut stream, root.path()).await;
            send(
                &mut stream,
                411,
                "delete",
                json!({"files":["folder"],"recursive":true}),
                None,
            )
            .await;
            for (count, changed, content) in [
                (2, file.clone(), "second draft\n"),
                (2, folder.join("new.txt"), "new file\n"),
                (3, file.clone(), "last draft\n"),
            ] {
                let (new, question) = question(&mut stream).await;
                assert_eq!(question["in_reply_to"], 411);
                assert_eq!(question["metadata"]["count"], count, "{question}");
                assert!(file.exists());
                std::fs::write(changed, content).unwrap();
                allow(&mut stream, new).await;
            }
            let result = terminal(&mut stream, 411).await;
            assert!(tool_result_is_error(&result));
            assert!(tool_result_text(&result).contains("The files kept changing while the question was open, so nothing was changed. Try again."));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "last draft\n");
            assert_eq!(
                std::fs::read_to_string(folder.join("new.txt")).unwrap(),
                "new file\n"
            );
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_undo_asks_again_if_a_new_operation_touched_the_same_file() {
    run_subc_bridge_production_test_with_dispatch(
        "personal_undo_asks_again_if_a_new_operation_touched_the_same_file",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession { mut stream, .. } = open_fake_daemon_session(input).await;
            let root = project_with_history();
            let path = root.path().join("draft.txt");
            std::fs::write(&path, "original draft\n").unwrap();
            bind(&mut stream, root.path()).await;
            approve(
                &mut stream,
                411,
                "write",
                json!({"path":"draft.txt","content":"first revision\n"}),
            )
            .await;
            let ask = pending(&mut stream, 412, "safety", json!({"op":"undo"})).await;
            approve(
                &mut stream,
                413,
                "write",
                json!({"path":"draft.txt","content":"second revision\n"}),
            )
            .await;
            allow(&mut stream, ask).await;
            let (new, request) = question(&mut stream).await;
            assert_ne!(new, ask);
            assert_eq!(request["in_reply_to"], 412);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "second revision\n");
            allow(&mut stream, new).await;
            let reply = terminal(&mut stream, 412).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "first revision\n");
            let ask = pending(
                &mut stream,
                414,
                "safety",
                json!({"op":"undo","path":"draft.txt"}),
            )
            .await;
            approve(
                &mut stream,
                415,
                "write",
                json!({"path":"draft.txt","content":"another revision\n"}),
            )
            .await;
            allow(&mut stream, ask).await;
            let (new, question) = question(&mut stream).await;
            assert_ne!(new, ask);
            assert_eq!(question["in_reply_to"], 414);
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "another revision\n"
            );
            allow(&mut stream, new).await;
            let reply = terminal(&mut stream, 414).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "first revision\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        dispatch_with_undo_preview,
    );
}

#[test]
fn personal_restore_asks_again_if_the_named_checkpoint_was_replaced() {
    run_subc_bridge_production_test(
        "personal_restore_asks_again_if_the_named_checkpoint_was_replaced",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession { mut stream, .. } = open_fake_daemon_session(input).await;
            let root = project_with_history();
            let path = root.path().join("draft.txt");
            std::fs::write(&path, "old checkpoint\n").unwrap();
            bind(&mut stream, root.path()).await;
            let checkpoint = json!({"op":"checkpoint","name":"before","files":["draft.txt"]});
            approve(&mut stream, 411, "safety", checkpoint.clone()).await;
            let ask = pending(
                &mut stream,
                412,
                "safety",
                json!({"op":"restore","name":"before"}),
            )
            .await;
            std::fs::write(&path, "new checkpoint\n").unwrap();
            approve(&mut stream, 413, "safety", checkpoint).await;
            std::fs::write(&path, "current draft\n").unwrap();
            allow(&mut stream, ask).await;
            let (new, question) = question(&mut stream).await;
            assert_ne!(new, ask);
            assert_eq!(question["in_reply_to"], 412);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "current draft\n");
            allow(&mut stream, new).await;
            let reply = terminal(&mut stream, 412).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new checkpoint\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_history_diff_undo_adds_deletes_and_shows_both_move_names() {
    run_subc_bridge_production_test_with_dispatch(
        "personal_history_diff_undo_adds_deletes_and_shows_both_move_names",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession { mut stream, .. } = open_fake_daemon_session(input).await;
            let root = project_with_history();
            let old = root.path().join("old.txt");
            let new = root.path().join("new.txt");
            let gone = root.path().join("gone.txt");
            let added = root.path().join("added.txt");
            std::fs::write(&old, "move before\n").unwrap();
            std::fs::write(&gone, "restored line\n").unwrap();
            bind(&mut stream, root.path()).await;
            approve(&mut stream, 411, "patch", json!({"patchText": "*** Begin Patch\n*** Add File: added.txt\n+created line\n*** Delete File: gone.txt\n*** Update File: old.txt\n*** Move to: new.txt\n@@\n-move before\n+move after\n*** End Patch"})).await;
            send(&mut stream, 412, "safety", json!({"op":"undo"}), None).await;
            let (ask, request) = question(&mut stream).await;
            let diff = request["metadata"]["diff"].as_str().unwrap();
            for path in ["added.txt", "gone.txt", "new.txt", "old.txt"] {
                assert!(diff.contains(path), "{diff}");
            }
            for line in [
                "--- /dev/null",
                "+++ /dev/null",
                "-created line",
                "+restored line",
                "-move after",
                "+move before",
            ] {
                assert!(diff.contains(line), "missing {line}: {diff}");
            }
            assert!(added.is_file() && new.is_file() && !old.exists() && !gone.exists());
            allow(&mut stream, ask).await;
            let reply = terminal(&mut stream, 412).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert!(!new.exists() && !added.exists());
            assert_eq!(std::fs::read_to_string(old).unwrap(), "move before\n");
            assert_eq!(std::fs::read_to_string(gone).unwrap(), "restored line\n");
            assert!(!String::from_utf8_lossy(&reply.body).contains("+restored line"));
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        dispatch_with_undo_preview,
    );
}

#[test]
fn personal_history_diff_restore_adds_binary_and_reasks_after_a_live_change() {
    run_subc_bridge_production_test(
        "personal_history_diff_restore_adds_binary_and_reasks_after_a_live_change",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession { mut stream, .. } = open_fake_daemon_session(input).await;
            let root = project_with_history();
            let image = root.path().join("image.png");
            let notes = root.path().join("notes.txt");
            let binary = b"\x89PNG\r\n\x1a\nprivate binary payload";
            std::fs::write(&image, binary).unwrap();
            std::fs::write(&notes, "saved notes\n").unwrap();
            bind_personal(&mut stream, root.path(), CH, 410, "pi").await;
            approve(
                &mut stream,
                411,
                "safety",
                json!({"op":"checkpoint","name":"before","files":["image.png","notes.txt"]}),
            )
            .await;
            std::fs::remove_file(&image).unwrap();
            std::fs::write(&notes, "first notes\n").unwrap();
            send(
                &mut stream,
                412,
                "safety",
                json!({"op":"restore","name":"before"}),
                None,
            )
            .await;
            let (ask, request) = question(&mut stream).await;
            assert_eq!(request["exception"], false);
            assert_eq!(request["metadata"]["checkpoint"], "before");
            assert_eq!(request["metadata"]["filepath"], "image.png");
            let diff = request["metadata"]["diff"].as_str().unwrap();
            for part in [
                "--- /dev/null",
                "image.png",
                &format!("Binary file added ({} bytes)", binary.len()),
                "-first notes",
                "+saved notes",
            ] {
                assert!(diff.contains(part), "{diff}");
            }
            assert!(!diff.contains("private binary payload"));
            std::fs::write(&notes, "newer notes\n").unwrap();
            allow(&mut stream, ask).await;
            let (again, request) = question(&mut stream).await;
            assert_ne!(again, ask);
            let diff = request["metadata"]["diff"].as_str().unwrap();
            assert!(diff.contains("-newer notes"), "{diff}");
            assert!(!image.exists());
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "newer notes\n");
            allow(&mut stream, again).await;
            let reply = terminal(&mut stream, 412).await;
            assert!(
                !tool_result_is_error(&reply),
                "{}",
                tool_result_text(&reply)
            );
            assert_eq!(std::fs::read(image).unwrap(), binary);
            assert_eq!(std::fs::read_to_string(notes).unwrap(), "saved notes\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_history_diff_unavailable_undo_still_asks_with_the_path() {
    run_subc_bridge_production_test_with_dispatch(
        "personal_history_diff_unavailable_undo_still_asks_with_the_path",
        Duration::from_secs(60),
        |input| async move {
            std::fs::write(&input.user_config_path, r#"{"backup":{"max_file_size":8}}"#).unwrap();
            let FakeDaemonSession { mut stream, .. } = open_fake_daemon_session(input).await;
            let root = project_with_history();
            let path = root.path().join("notes.txt");
            std::fs::write(&path, "outside the backup size limit\n").unwrap();
            bind(&mut stream, root.path()).await;
            approve(
                &mut stream,
                411,
                "write",
                json!({"path":"notes.txt","content":"new notes\n"}),
            )
            .await;
            send(
                &mut stream,
                412,
                "safety",
                json!({"op":"undo","path":"notes.txt"}),
                None,
            )
            .await;
            let frame = read_frame_timeout(&mut stream, "undo permission question").await;
            let wire: Value = serde_json::from_slice(&frame.body).unwrap();
            assert!(wire["params"]["message"]
                .as_str()
                .unwrap()
                .ends_with("The change can't be shown."));
            let (ask, request) = decode_question(frame, CH);
            assert_eq!(request["patterns"], json!(["notes.txt"]));
            assert!(request["metadata"].get("diff").is_none());
            allow(&mut stream, ask).await;
            let reply = terminal(&mut stream, 412).await;
            assert!(tool_result_is_error(&reply), "{}", tool_result_text(&reply));
            assert_eq!(std::fs::read_to_string(path).unwrap(), "new notes\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        dispatch_with_undo_preview,
    );
}

async fn step_call(
    stream: &mut tokio::net::TcpStream,
    corr: u64,
    name: &str,
    args: Value,
    index: u32,
    earlier: &[u32],
) -> u64 {
    send_envelope(stream, corr, json!({
        "name": name, "arguments": args, "preset": "head", "call_key":format!("personal-{corr}"),
        "step":{"message_id":"one-step", "index":index, "earlier":earlier,"done":[]},
    })).await;
    let (reverse, ask) = question(stream).await;
    assert_eq!(ask["in_reply_to"], corr, "{ask}");
    reverse
}

#[test]
fn personal_read_waits_for_the_earlier_write_it_names() {
    run_subc_bridge_production_test(
        "personal_read_waits_for_the_earlier_write_it_names",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            std::fs::write(root1.join("state.txt"), "before write\n").unwrap();
            let write = step_call(
                &mut stream,
                411,
                "write",
                json!({"path":"state.txt","content":"after write\n"}),
                0,
                &[],
            )
            .await;
            let read = step_call(
                &mut stream,
                412,
                "read",
                json!({"path":"state.txt"}),
                1,
                &[0],
            )
            .await;
            allow(&mut stream, read).await;
            let independent = step_call(
                &mut stream,
                413,
                "read",
                json!({"path":"state.txt"}),
                2,
                &[],
            )
            .await;
            allow(&mut stream, independent).await;
            assert!(tool_result_text(&terminal(&mut stream, 413).await).contains("before write"));
            assert!(
                tokio::time::timeout(
                    Duration::from_millis(150),
                    read_frame_timeout(&mut stream, "reader that must still be waiting"),
                )
                .await
                .is_err(),
                "earlier write has not answered yet"
            );
            allow(&mut stream, write).await;
            let mut saw_read = false;
            for _ in 0..2 {
                let result = read_frame_timeout(&mut stream, "ordered read and write").await;
                assert_eq!(result.header.ty, FrameType::Response);
                assert!(
                    !tool_result_is_error(&result),
                    "{}",
                    tool_result_text(&result)
                );
                if result.header.corr == 412 {
                    assert!(tool_result_text(&result).contains("after write"));
                    saw_read = true;
                } else {
                    assert_eq!(result.header.corr, 411);
                }
            }
            assert!(saw_read);
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

#[test]
fn personal_read_runs_as_soon_as_the_earlier_write_is_declined_or_cancelled() {
    run_subc_bridge_production_test(
        "personal_read_runs_as_soon_as_the_earlier_write_is_declined_or_cancelled",
        Duration::from_secs(60),
        |input| async move {
            let FakeDaemonSession {
                mut stream, root1, ..
            } = open_fake_daemon_session(input).await;
            bind(&mut stream, &root1).await;
            let path = root1.join("state.txt");
            std::fs::write(&path, "unchanged file\n").unwrap();
            for (corr, index, cancel) in [(411, 0, false), (415, 2, true)] {
                let write = step_call(
                    &mut stream,
                    corr,
                    "write",
                    json!({"path":"state.txt","content":"do not write\n"}),
                    index,
                    &[],
                )
                .await;
                let read = step_call(
                    &mut stream,
                    corr + 1,
                    "read",
                    json!({"path":"state.txt"}),
                    index + 1,
                    &[index],
                )
                .await;
                allow(&mut stream, read).await;
                let barrier = step_call(
                    &mut stream,
                    corr + 2,
                    "read",
                    json!({"path":"state.txt"}),
                    index + 4,
                    &[],
                )
                .await;
                allow(&mut stream, barrier).await;
                assert_eq!(
                    terminal(&mut stream, corr + 2).await.header.ty,
                    FrameType::Response
                );
                if cancel {
                    send_frame(
                        &mut stream,
                        Frame::build(
                            FrameType::Cancel,
                            Flags::new(false, Priority::Interactive, false),
                            CH,
                            1,
                            corr,
                            Vec::new(),
                        )
                        .unwrap(),
                    )
                    .await;
                } else {
                    send_bash_elicitation_reply(
                        &mut stream,
                        CH,
                        write,
                        answer("decline", "rejected", "deny"),
                    )
                    .await;
                }
                tokio::time::timeout(Duration::from_secs(2), async {
                    let (mut wrote, mut read, mut withdrawn) = (false, false, !cancel);
                    while !(wrote && read && withdrawn) {
                        let reply = read_frame_timeout(
                            &mut stream,
                            "declined/cancelled writer and waiting reader",
                        )
                        .await;
                        match reply.header.corr {
                            id if id == corr => {
                                assert!(
                                    reply.header.ty == FrameType::Error
                                        || tool_result_is_error(&reply)
                                );
                                wrote = true;
                            }
                            id if id == corr + 1 => {
                                assert!(tool_result_text(&reply).contains("unchanged file"));
                                read = true;
                            }
                            id if id == write && cancel => {
                                assert_eq!(reply.header.ty, FrameType::Cancel);
                                withdrawn = true;
                            }
                            id => panic!("unexpected reply {id}"),
                        }
                    }
                })
                .await
                .expect("stopping or refusing the write must release its reader");
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "unchanged file\n");
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}
