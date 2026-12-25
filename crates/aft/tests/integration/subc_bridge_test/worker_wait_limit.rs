use super::*;

// Startup admission ends at the earlier of 15 seconds and the worker wait
// limit, so the limit is also the budget for building the command's
// environment. On a loaded macOS runner that alone took over 1.5 s, and the
// call was refused before the test could see the detach. Windows keeps
// the full 15 seconds.
pub(super) const WAIT_LIMIT_MS: u64 = if cfg!(windows) { 16_000 } else { 6_000 };

pub(super) async fn drive_daemon(input: FakeDaemonInput) {
    let FakeDaemonSession {
        mut stream, root1, ..
    } = open_fake_daemon_session(input).await;
    bind_route1(&mut stream, &root1).await;
    let wait_limit = Duration::from_millis(WAIT_LIMIT_MS);
    let reply_budget = if cfg!(windows) {
        wait_limit + Duration::from_secs(30)
    } else {
        Duration::from_secs(15)
    };
    // Both calls run at the same time, so the test waits the limit out once.
    let mut calls = Vec::new();
    for (corr, mode) in [(140_u64, "wait"), (141_u64, "block_to_completion")] {
        let marker = root1.join(format!("worker-{mode}-started"));
        let release = root1.join(format!("worker-{mode}-release"));
        let release_guard = ReleaseOnDrop::new(release.clone());
        let mut arguments = json!({
            "command": format!("{}; {}", print_line_command("started"), hold_bash_until_release_command(&marker, &release, "worker-done")),
            "foreground_orchestrate": true,
            "compressed": false,
        });
        arguments[mode] = json!(true);
        let body = json!({ "name": "bash", "arguments": arguments, "worker_session": true });
        let started = Instant::now();
        send_frame(
            &mut stream,
            Frame::build(
                FrameType::Request,
                Flags::new(false, Priority::Interactive, false),
                1,
                1,
                corr,
                serde_json::to_vec(&body).expect("worker limit tool call body"),
            )
            .expect("worker limit tool call frame"),
        )
        .await;
        calls.push((corr, mode, marker, release_guard, started));
    }
    let mut replies = std::collections::HashMap::new();
    for _ in &calls {
        let frame = read_frame_within(&mut stream, reply_budget, "worker limit bash")
            .await
            .expect("worker limit bash reply");
        replies.insert(frame.header.corr, (frame, Instant::now()));
    }
    for (corr, mode, marker, _release_guard, started) in calls {
        let (frame, answered) = replies.remove(&corr).expect("a reply for each call");
        let elapsed = answered - started;
        let text = tool_result_text(&frame);
        assert!(!tool_result_is_error(&frame), "{mode}: {text}");
        assert!(
            elapsed >= wait_limit - Duration::from_millis(100) && elapsed < reply_budget,
            "{mode}: the call must return at the {wait_limit:?} limit, took {elapsed:?}"
        );
        assert!(
            text.contains(&format!(
                "still running after {}s",
                wait_limit.as_secs_f64()
            )),
            "{mode}: {text:?}"
        );
        assert!(text.contains("it was not killed"), "{mode}: {text:?}");
        assert!(text.contains("AFT kills this task at "), "{mode}: {text:?}");
        // The wait cap starts at request receipt, not at shell startup. A slow
        // shell can legitimately hand back before producing its first output.
        // Check that output causally via status below, without moving the cap.
        // When the reply watchdog wins, the reply was prepared without reading
        // output and says so instead of claiming there is none.
        assert!(
            text.contains("Recent output:\nstarted")
                || text.contains("No output yet.")
                || text.contains("Its output was not read for this reply"),
            "{mode}: {text:?}"
        );
        let task_id = extract_bash_task_id(&text);
        let status_deadline = if cfg!(windows) {
            Instant::now() + Duration::from_secs(30)
        } else {
            started + Duration::from_secs(15)
        };
        let status = loop {
            assert!(
                Instant::now() < status_deadline,
                "{mode}: command never started"
            );
            send_tool_call(
                &mut stream,
                1,
                corr + 100,
                "bash_status",
                json!({ "params": { "task_id": task_id } }),
            )
            .await;
            let frame = read_frame_timeout(&mut stream, "worker limit status").await;
            assert_eq!(frame.header.corr, corr + 100);
            assert!(
                !tool_result_is_error(&frame),
                "{mode}: {}",
                tool_result_text(&frame)
            );
            let status = tool_response_json(&frame);
            assert_eq!(
                status["status"], "running",
                "{mode}: the command keeps running: {status:?}"
            );
            if marker.exists()
                && status["output_preview"]
                    .as_str()
                    .is_some_and(|output| output.contains("started"))
            {
                break status;
            }
        };
        // The handoff has no structured deadline; bash_status reports its source.
        let expected_deadline = match status["hard_kill"]["source"].as_str() {
            Some("scoped_default") => "(its default background limit; worker waits can extend this deadline, but cannot extend the fixed Linux task scope limit)",
            Some("default") => "(its current deadline). Keep watching to extend it, or set a longer `timeout` when launching a future command.",
            source => panic!("{mode}: unexpected default deadline source {source:?}: {status}"),
        };
        assert!(text.contains(expected_deadline), "{mode}: {text:?}");
        let child = WorkerBashChild::observe(
            status["child_pid"].as_u64().expect("worker bash child pid") as u32,
        );
        send_tool_call(
            &mut stream,
            1,
            corr + 200,
            "bash_kill",
            json!({ "params": { "task_id": task_id } }),
        )
        .await;
        let killed = read_frame_timeout(&mut stream, "worker limit bash kill").await;
        assert_eq!(killed.header.corr, corr + 200);
        assert!(
            !tool_result_is_error(&killed),
            "{mode}: {}",
            tool_result_text(&killed)
        );
        assert_eq!(tool_response_json(&killed)["status"], "killed", "{mode}");
        child.assert_reaped();
    }
    send_connection_goodbye(&mut stream).await;
}
