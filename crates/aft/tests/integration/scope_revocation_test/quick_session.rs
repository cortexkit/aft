//! A quick session is a chat in a project folder that belongs to no agent. The
//! daemon stamps it as a head scope of Prefrontal with a project and a folder,
//! but without an `agent_id`. Two of them in one project share the root, the
//! harness and the runner, so only their session and scope tell them apart.

use super::*;

const PROJECT: &str = "project-quick";

fn quick_stamp(root: &Path, scope_ref: &str) -> subc_protocol::scope::ScopeStamp {
    let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
        "owner": {"kind":"reserved", "module_id":PREFRONTAL},
        "ref":scope_ref, "scope_epoch":1, "kind":"head",
        "project_id":PROJECT, "workdir":root,
        "owner_authorized":true
    }))
    .unwrap();
    assert!(stamp.attributes.is_empty());
    stamp
}

/// The daemon's side of the connection. Frames that answer no request, such as
/// task completions, are kept with the channel they arrived on.
struct Wire<'a> {
    stream: &'a mut tokio::net::TcpStream,
    corr: u64,
    pushes: Vec<(u16, String)>,
}

impl Wire<'_> {
    async fn bind(&mut self, root: &Path, channel: u16, name: &str) {
        bind_route_as(
            self.stream,
            root,
            channel,
            Some(subc_protocol::call_mode::CallMode::Classic),
            Some(quick_stamp(root, &format!("scope:{name}"))),
            name,
            // Completions reach this host as pushes. A model runner gets the same
            // completion as a message to its session, addressed by the task's scope.
            Principal::Direct,
            false,
        )
        .await;
    }

    async fn request(&mut self, channel: u16, body: Value) -> Frame {
        self.corr += 1;
        let corr = self.corr;
        provider_op(self.stream, channel, corr, body).await;
        loop {
            let frame = self.next("quick session reply").await;
            if frame.header.channel == channel
                && frame.header.corr == corr
                && matches!(frame.header.ty, FrameType::Response | FrameType::Error)
            {
                return frame;
            }
            self.keep(frame);
        }
    }

    /// Unlike `read_frame_timeout`, this returns pushes too.
    async fn next(&mut self, label: &str) -> Frame {
        tokio::time::timeout(Duration::from_secs(30), read_subc_frame(self.stream))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
            .expect("read frame")
            .unwrap_or_else(|| panic!("EOF waiting for {label}"))
    }

    fn keep(&mut self, frame: Frame) {
        let body = String::from_utf8_lossy(&frame.body).into_owned();
        assert_eq!(frame.header.ty, FrameType::Push, "{body}");
        self.pushes.push((frame.header.channel, body));
    }

    async fn tool(&mut self, channel: u16, name: &str, arguments: Value) -> String {
        let frame = self
            .request(
                channel,
                json!({"name":name, "preset":"head", "arguments":arguments}),
            )
            .await;
        assert_eq!(
            frame.header.ty,
            FrameType::Response,
            "{name}: {}",
            String::from_utf8_lossy(&frame.body)
        );
        reply_text(&frame)
    }

    /// The channel that is told about the end of `task`.
    async fn completion_channel(&mut self, task: &str) -> u16 {
        loop {
            if let Some((channel, _)) = self
                .pushes
                .iter()
                .find(|(_, body)| body.contains("bash_completed") && body.contains(task))
            {
                return *channel;
            }
            let frame = self.next("quick session completion").await;
            self.keep(frame);
        }
    }
}

#[test]
fn quick_sessions_without_an_agent_work_and_stay_apart() {
    run_subc_bridge_test_with_dispatch(
        "quick-sessions",
        Duration::from_secs(60),
        |input| async move {
            use subc_protocol::scope::ScopeStatus;
            // Fixture roots live under the system temp directory, where undo
            // snapshots are otherwise skipped.
            let _backups = set_test_env("AFT_TEST_ALLOW_TEMP_BACKUPS", "1");
            let mut daemon = open_scope_daemon_session(input).await;
            let root = daemon.root1.clone();
            let mut wire = Wire {
                stream: &mut daemon.stream,
                corr: 100,
                pushes: Vec::new(),
            };
            let (a, b) = (1, 2);
            wire.bind(&root, a, "quick-a").await;
            wire.bind(&root, b, "quick-b").await;

            for channel in [a, b] {
                let selected = ["bash", "edit", "read", "safety"];
                let frame = wire
                    .request(
                        channel,
                        json!({"op":"tool.catalog", "preset":"head", "params":{"tools":selected}}),
                    )
                    .await;
                let catalog = reply_json(&frame);
                assert_eq!(frame.header.ty, FrameType::Response, "{catalog}");
                let mut served: Vec<_> = catalog["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool["name"].as_str().unwrap())
                    .collect();
                served.sort_unstable();
                assert_eq!(served, selected);
            }

            let file = root.join("quick.txt");
            std::fs::write(&file, "one\n").unwrap();
            let read = wire.tool(a, "read", json!({"path":&file})).await;
            assert!(read.contains("one"), "{read}");
            for (channel, old, new) in [(a, "one", "from a"), (b, "from a", "from b")] {
                wire.tool(
                    channel,
                    "edit",
                    json!({"path":&file, "edits":[{"oldString":old, "newString":new}]}),
                )
                .await;
                assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("{new}\n"));
            }
            // Each history holds only its own session's edit. Were the two
            // shared, one session could undo both.
            let undo = json!({"op":"undo", "path":&file});
            wire.tool(b, "safety", undo.clone()).await;
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "from a\n");
            wire.request(
                b,
                json!({"name":"safety", "preset":"head", "arguments":undo}),
            )
            .await;
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "from a\n");
            wire.tool(a, "safety", undo).await;
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\n");

            let output = wire
                .tool(
                    a,
                    "bash",
                    json!({"command":"echo foreground-$((40+2))", "wait":true}),
                )
                .await;
            assert!(output.contains("foreground-42"), "{output}");
            for (channel, session, other) in [(a, "quick-a", "quick-b"), (b, "quick-b", "quick-a")]
            {
                let marker = root.join(format!("done-{session}"));
                wire.tool(
                    channel,
                    "bash",
                    json!({"command":format!("echo done > '{}'", marker.display()), "background":true}),
                )
                .await;
                let (registry, task) = observed_task(&marker).await;
                assert_eq!(wire.completion_channel(&task).await, channel);
                assert!(registry.status(&task, session, None, None, 0).is_some());
                assert!(registry.status(&task, other, None, None, 0).is_none());
            }

            let mut running = Vec::new();
            for (channel, session) in [(a, "quick-a"), (b, "quick-b")] {
                let marker = root.join(format!("pid-{session}"));
                wire.tool(
                    channel,
                    "bash",
                    json!({"command":format!("echo $$ > '{}'; exec sleep 60", marker.display()), "background":true}),
                )
                .await;
                let pid = child_pid(&marker).await;
                running.push((pid, ChildCleanup(pid), marker));
            }

            // The daemon says one session ended. Only its command stops.
            send_route_goodbye(wire.stream, a, 9_000).await;
            let request =
                describe_scope_phase(wire.stream, "quick session end", "scope:quick-a").await;
            answer(wire.stream, &request, ScopeStatus::Ended, true, Some(1)).await;
            wait_dead(running[0].0).await;
            assert_scope_kill_settled_as(
                &running[0].2,
                "quick-a",
                "scope_revoked",
                "killed (scope revoked)",
            )
            .await;
            assert!(alive(running[1].0), "the other quick session goes on");
            let read = wire.tool(b, "read", json!({"path":&file})).await;
            assert!(read.contains("one"), "{read}");
            send_connection_goodbye(wire.stream).await;
        },
        |_, _, _| {},
        observing_dispatch,
    );
}
