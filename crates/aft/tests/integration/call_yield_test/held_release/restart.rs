//! Held release across a restart of AFT itself. After the restart the call's
//! live detach target is gone, so a release rebuilds it from the task and the
//! ledger row. These tests run real AFT processes against a fake daemon that
//! also plays the session runner, so the completion notice can be counted.

use super::ordering::{hold_bash_task, normalized};
use super::*;
use crate::subc_detach_test::{write_user_config, ModuleProcess};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};

/// A fake daemon: module connections arrive on `modules`; a route AFT opens
/// to Broca is served as a runner whose notices arrive on `notices`.
pub(super) struct Daemon {
    modules: mpsc::UnboundedReceiver<(tokio::net::TcpStream, Frame)>,
    pub(super) notices: mpsc::UnboundedReceiver<(String, Value)>,
    pub(super) scope: std::sync::Arc<RunnerScope>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Write the connection file AFT reads, naming a daemon new enough to open
/// routes to session runners, and listen on its endpoint.
fn listen(conn_dir: &Path) -> TcpListener {
    // The connection-file contract rejects writable shared parents.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(conn_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let info = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().unwrap().port(),
        }],
        key: vec![0x42; subc_transport::KEY_LEN],
        daemon_id: [0x24; subc_transport::DAEMON_ID_LEN],
        pid: std::process::id(),
        daemon_ver: FAKE_DAEMON_VERSION.to_string(),
    };
    connection_file::write_atomic(&conn_dir.join("subc-connection.json"), &info).unwrap();
    TcpListener::from_std(listener).unwrap()
}

pub(super) async fn start_daemon(conn_dir: &Path) -> Daemon {
    let listener = listen(conn_dir);
    let (modules_tx, modules) = mpsc::unbounded_channel();
    let (notices_tx, notices) = mpsc::unbounded_channel();
    let scope = std::sync::Arc::<RunnerScope>::default();
    let runner_scope = scope.clone();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let modules = modules_tx.clone();
            let notices = notices_tx.clone();
            let scope = runner_scope.clone();
            tokio::spawn(async move {
                if authenticate_server(
                    &mut stream,
                    &[0x42; subc_transport::KEY_LEN],
                    &[0x24; subc_transport::DAEMON_ID_LEN],
                    FAKE_DAEMON_VERSION,
                    Duration::from_secs(5),
                )
                .await
                .is_err()
                {
                    return;
                }
                let Ok(Some(first)) = crate::subc_fake::read_frame(&mut stream).await else {
                    return;
                };
                if first.header.ty == FrameType::Hello && first.header.channel == 0 {
                    let _ = modules.send((stream, first));
                } else {
                    serve_runner_stream(stream, first, notices, scope).await;
                }
            });
        }
    });
    Daemon {
        modules,
        notices,
        scope,
        task,
    }
}

static SPAWNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The AFT binary in subc mode, launched the way the daemon launches it, so it
/// may address session runners.
pub(super) fn spawn_aft(dirs: &Dirs) -> ModuleProcess {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new(crate::test_helpers::aft_binary::aft_binary());
    command
        .arg("--subc")
        .arg(dirs.conn.path().join("subc-connection.json"))
        .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
        .env("XDG_CONFIG_HOME", dirs.config.path())
        .env("XDG_DATA_HOME", dirs.data.path())
        .env("SUBC_MODULE_ID", "aft")
        .env("SUBC_LAUNCH_NONCE", "test-launch-nonce")
        .env_remove("AFT_STORAGE_DIR")
        .env_remove("AFT_DATA_HOME")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(
            std::fs::File::create(dirs.data.path().join(format!(
                "aft-{}.stderr",
                SPAWNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            )))
            .unwrap(),
        );
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    ModuleProcess {
        child: command.spawn().expect("spawn aft"),
    }
}

pub(super) async fn accept(daemon: &mut Daemon, ops: &[&str]) -> tokio::net::TcpStream {
    let (mut stream, hello) = tokio::time::timeout(Duration::from_secs(30), daemon.modules.recv())
        .await
        .expect("AFT never connected")
        .expect("daemon stopped");
    send_frame(
        &mut stream,
        Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            hello.header.corr,
            serde_json::to_vec(&subc_protocol::ModuleHelloAckBody {
                negotiated_ver: subc_protocol::PROTOCOL_VERSION,
                subc_ops: ops.iter().map(|op| (*op).into()).collect(),
                subc_capabilities: Vec::new(),
                storage: None,
                machine_id: None,
                resume_token: None,
            })
            .unwrap(),
        )
        .unwrap(),
    )
    .await;
    stream
}

pub(super) struct Dirs {
    pub(super) project: tempfile::TempDir,
    _storage: tempfile::TempDir,
    pub(super) conn: tempfile::TempDir,
    config: tempfile::TempDir,
    data: tempfile::TempDir,
}

pub(super) fn dirs() -> Dirs {
    let dirs = Dirs {
        project: tempfile::tempdir().unwrap(),
        _storage: tempfile::tempdir().unwrap(),
        conn: tempfile::tempdir().unwrap(),
        config: tempfile::tempdir().unwrap(),
        data: tempfile::tempdir().unwrap(),
    };
    write_user_config(dirs.config.path(), dirs._storage.path());
    write_config(dirs.project.path());
    dirs
}

/// Ends the module's connection and waits for the process to exit.
pub(super) async fn stop_aft(stream: &mut tokio::net::TcpStream, mut aft: ModuleProcess) {
    send_connection_goodbye(stream).await;
    let exit = aft.wait_for_exit("AFT after goodbye");
    assert!(exit.success(), "AFT exit status: {exit}");
}

pub(super) fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(120), test)
                .await
                .expect("test timed out")
        });
}

/// A call held across a runner restart stays releasable after AFT itself
/// restarts. Its late entry is still the live person handoff's reply, with
/// the kill deadline, and the session gets exactly one notice.
#[test]
fn held_release_after_aft_restarts_is_the_live_handoff_reply() {
    run(async {
        let dirs = dirs();
        let root = dirs.project.path().to_path_buf();
        let mut daemon = start_daemon(dirs.conn.path()).await;

        let first = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[]).await;
        bind_head(
            &mut stream,
            &root,
            1,
            NOTICE_SESSION,
            broca(),
            &YIELD_CONSUMER,
        )
        .await;
        let mut inbox = Inbox::default();
        wait_for_ledger(&mut stream, &mut inbox, 1, 900).await;
        let (key, release, pid, task) =
            hold_bash_task(&mut stream, &mut inbox, &root, "aft-restart").await;
        let _release = crate::helpers::ReleaseOnDrop::new(release.clone());
        stop_aft(&mut stream, first).await;
        drop(stream);
        assert!(alive(pid), "AFT's restart must not stop the held command");

        let second = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[]).await;
        let mut inbox = Inbox::default();
        bind_head(&mut stream, &root, 1, SESSION, broca(), &YIELD_CONSUMER).await;
        bind_head(
            &mut stream,
            &root,
            2,
            NOTICE_SESSION,
            broca(),
            &RELEASE_CONSUMER,
        )
        .await;
        wait_for_ledger(&mut stream, &mut inbox, 1, 900).await;

        // A bash wait handed back live by a person's message: the reply the
        // release after the restart must match.
        let live_key = unique("live-after-restart");
        let live_release = root.join("live-after-restart.release");
        let _live_release = crate::helpers::ReleaseOnDrop::new(live_release.clone());
        call(&mut stream, 1, 50, "bash", &live_key,
            json!({"description":"Wait across a runner restart", "command":held_command(&root.join("live-after-restart.pid"), &live_release), "wait":true, "timeout":60000}),
        ).await;
        let handoff = serde_json::to_vec(&yield_body(&live_key, PERSON_MESSAGE)).unwrap();
        request_handoff(&mut stream, &mut inbox, 1, 60, &handoff).await;
        let live = body(
            &inbox
                .reply(&mut stream, 1, 50, Duration::from_secs(5), "live handoff")
                .await,
        );

        send_yield(&mut stream, 2, 300, &key).await;
        assert_eq!(
            answer(
                &inbox
                    .reply(&mut stream, 2, 300, Duration::from_secs(10), "held release")
                    .await
            ),
            json!({"answer":"accepted"})
        );
        let released = late_result(&mut stream, &mut inbox, 2, &key).await;
        let text = released["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(&task), "{text}");
        assert!(
            text.contains("Detached because a user message arrived.")
                && text.contains("(the `timeout` you passed)"),
            "the release must name the task's kill deadline: {text}"
        );
        assert_eq!(
            normalized(&released["content"]),
            normalized(&live["content"])
        );
        assert_eq!(
            normalized(&released).get("structuredContent"),
            normalized(&live).get("structuredContent")
        );
        assert!(alive(pid), "release must not stop the command");

        std::fs::write(&release, "").unwrap();
        let Ok(Some((session, notice))) =
            tokio::time::timeout(Duration::from_secs(20), daemon.notices.recv()).await
        else {
            request(
                &mut stream,
                2,
                302,
                json!({"name":"bash_status", "preset":"head", "arguments":{"taskId":task}}),
            )
            .await;
            let status = inbox
                .reply(&mut stream, 2, 302, Duration::from_secs(10), "bash_status")
                .await;
            let mut logs = String::new();
            for entry in std::fs::read_dir(dirs.data.path()).unwrap().flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "stderr") {
                    let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
                    let lines: Vec<_> = text
                        .lines()
                        .filter(|line| {
                            line.contains(&task)
                                || line.contains("notice")
                                || line.contains("runner")
                                || line.contains("completion")
                        })
                        .collect();
                    logs.push_str(&format!(
                        "--- {}\n{}\n",
                        entry.path().display(),
                        lines[lines.len().saturating_sub(60)..].join("\n")
                    ));
                }
            }
            panic!(
                "completion notice timed out; status: {}\n{logs}",
                String::from_utf8_lossy(&status.body)
            );
        };
        assert_eq!(session, NOTICE_SESSION);
        assert!(notice.to_string().contains(&task), "{notice}");
        if let Ok(Some((_, repeated))) =
            tokio::time::timeout(Duration::from_secs(1), daemon.notices.recv()).await
        {
            panic!("completion notice was repeated: {repeated}");
        }
        assert_eq!(
            late_entries(&mut stream, &mut inbox, 2, 301, &key)
                .await
                .len(),
            1
        );
        std::fs::write(&live_release, "").unwrap();
        stop_aft(&mut stream, second).await;
    });
}

#[test]
fn bash_drain_handoff_keeps_one_completion_notice_after_restart() {
    run(async {
        let dirs = dirs();
        let root = dirs.project.path();
        let mut daemon = start_daemon(dirs.conn.path()).await;
        let first = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[]).await;
        bind_head(
            &mut stream,
            root,
            1,
            NOTICE_SESSION,
            broca(),
            &YIELD_CONSUMER,
        )
        .await;
        let mut inbox = Inbox::default();
        wait_for_ledger(&mut stream, &mut inbox, 1, 900).await;
        let release = root.join("drain-handoff.release");
        let _release = crate::helpers::ReleaseOnDrop::new(release.clone());
        let pid_path = root.join("drain-handoff.pid");
        let key = unique("drain-handoff");
        call(&mut stream, 1, 100, "bash", &key,
            json!({"description":"Wait across a module drain", "command":held_command(&pid_path, &release), "wait":true, "timeout":60000}),
        ).await;
        let pid = read_pid(&pid_path).await;
        send_module_draining(&mut stream).await;
        let frame = inbox
            .reply(
                &mut stream,
                1,
                100,
                Duration::from_secs(10),
                "drain handoff",
            )
            .await;
        let result = answer(&frame);
        assert!(result.get("held").is_none(), "{result}");
        assert_ne!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let task = text
            .strip_prefix("call detached; command still running in the background as ")
            .and_then(|tail| tail.split_once('.'))
            .map(|(task, _)| task)
            .filter(|task| task.starts_with("bash-"))
            .expect(text);
        assert!(
            text.contains("Detached because AFT is restarting."),
            "{text}"
        );
        stop_aft(&mut stream, first).await;
        drop(stream);
        assert!(alive(pid), "the shell should survive AFT's restart");

        let second = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[]).await;
        bind_head(
            &mut stream,
            root,
            2,
            NOTICE_SESSION,
            broca(),
            &YIELD_CONSUMER,
        )
        .await;
        let mut inbox = Inbox::default();
        wait_for_ledger(&mut stream, &mut inbox, 2, 900).await;
        std::fs::write(&release, "").unwrap();
        let (session, notice) =
            tokio::time::timeout(Duration::from_secs(20), daemon.notices.recv())
                .await
                .expect("shell completion must reach the runner")
                .unwrap();
        assert_eq!(session, NOTICE_SESSION);
        assert!(notice.to_string().contains(task), "{notice}");
        assert!(
            tokio::time::timeout(Duration::from_secs(1), daemon.notices.recv())
                .await
                .is_err(),
            "the same shell completion must not send another notice"
        );
        stop_aft(&mut stream, second).await;
    });
}

/// AFT holds a code-mode run's bash call itself when it drains. Such a hold
/// passes the ledger's eligibility check, but its route is never a head
/// agent's, so a release is refused and changes nothing.
#[test]
fn held_release_of_a_drain_hold_is_refused_after_aft_restarts() {
    run(async {
        let dirs = dirs();
        let root = dirs.project.path().to_path_buf();
        let mut daemon = start_daemon(dirs.conn.path()).await;
        // A code-mode run opened under a head agent's scope.
        let head: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal"},
            "ref": "held-release-head-scope", "scope_epoch": 1, "kind": "head",
            "attributes": {"agent_id": "agent-drain"},
            "owner_authorized": true
        }))
        .unwrap();
        let scope: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal"},
            "ref": "held-release-run-scope", "scope_epoch": 1, "kind": "ephemeral",
            "attributes": {"agent_id": "agent-drain", "run_id": "run-drain"},
            "parent": {"owner": {"kind": "reserved", "module_id": "prefrontal"}, "ref": "held-release-head-scope", "scope_epoch": 1},
            "parent_state": "linked",
            "owner_authorized": true,
            "expires_at_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64 + 120_000
        }))
        .unwrap();

        let first = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[subc_protocol::scope::SCOPE_DESCRIBE_OP]).await;
        bind_mode(
            &mut stream,
            &root,
            3,
            &YIELD_CONSUMER,
            head.clone(),
            subc_protocol::call_mode::CallMode::Classic,
        )
        .await;
        bind_mode(
            &mut stream,
            &root,
            1,
            &["tool-result/v1", "held-reply/v1", "call-yield/v1"],
            scope.clone(),
            subc_protocol::call_mode::CallMode::Codemode,
        )
        .await;
        let mut inbox = Inbox::default();
        wait_for_ledger(&mut stream, &mut inbox, 1, 900).await;
        let key = unique("drain-hold");
        let release = root.join("drain-hold.release");
        let _release = crate::helpers::ReleaseOnDrop::new(release.clone());
        let pid_path = root.join("drain-hold.pid");
        call(&mut stream, 1, 100, "bash", &key,
            json!({"description":"Wait across a module drain", "command":held_command(&pid_path, &release), "wait":true, "timeout":60000}),
        ).await;
        let until = Instant::now() + Duration::from_secs(20);
        while !pid_path.is_file() {
            answer_describes(&mut stream, &mut inbox, &[&head, &scope]).await;
            assert!(
                Instant::now() < until,
                "the code-mode command never started: {:?}",
                inbox.frames.iter().map(body).collect::<Vec<_>>()
            );
        }
        let pid = read_pid(&pid_path).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        send_module_draining(&mut stream).await;
        let held = answer(
            &reply_answering_describes(&mut stream, &mut inbox, 1, 100, &[&head, &scope]).await,
        );
        assert_eq!(held["held"]["reason"], "running", "{held}");
        assert!(held["held"].get("yielded").is_none(), "{held}");
        stop_aft(&mut stream, first).await;
        drop(stream);
        assert!(alive(pid), "AFT's restart must not stop the held command");

        let second = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[subc_protocol::scope::SCOPE_DESCRIBE_OP]).await;
        let mut inbox = Inbox::default();
        bind_mode(
            &mut stream,
            &root,
            3,
            &YIELD_CONSUMER,
            head.clone(),
            subc_protocol::call_mode::CallMode::Classic,
        )
        .await;
        bind_mode(
            &mut stream,
            &root,
            2,
            &RELEASE_CONSUMER,
            scope.clone(),
            subc_protocol::call_mode::CallMode::Classic,
        )
        .await;
        wait_for_ledger(&mut stream, &mut inbox, 2, 900).await;
        send_yield(&mut stream, 2, 300, &key).await;
        assert_eq!(
            answer(
                &reply_answering_describes(&mut stream, &mut inbox, 2, 300, &[&head, &scope]).await
            ),
            json!({"answer":"not_yieldable","reason":"scope_not_yieldable"})
        );
        assert!(late_entries(&mut stream, &mut inbox, 2, 301, &key)
            .await
            .is_empty());
        assert!(alive(pid), "a refused release must not stop the command");
        assert!(
            daemon.notices.try_recv().is_err(),
            "a refused release must not notify the session"
        );
        std::fs::write(&release, "").unwrap();
        let result = late_result(&mut stream, &mut inbox, 2, &key).await;
        assert!(
            result["content"].to_string().contains("released"),
            "the command's own result settles the call: {result}"
        );
        stop_aft(&mut stream, second).await;
    });
}

/// Bind route `channel` in [`NOTICE_SESSION`] as Broca with an explicit call mode.
async fn bind_mode(
    stream: &mut tokio::net::TcpStream,
    root: &Path,
    channel: u16,
    consumer: &[&str],
    scope: subc_protocol::scope::ScopeStamp,
    call_mode: subc_protocol::call_mode::CallMode,
) {
    let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
        route_channel: channel,
        epoch: 1,
        target: RouteTarget::ToolProvider {
            module_id: "aft".into(),
        },
        identity: BindIdentity::new("opencode", NOTICE_SESSION),
        principal: Some(broca()),
        consumer_capabilities: Some(consumer.iter().map(|cap| cap.to_string()).collect()),
        admission_facts: Default::default(),
        scope: Some(scope),
        role_versions: Some(std::collections::BTreeMap::from([(
            "tool-provider".into(),
            "v1".into(),
        )])),
        call_mode: Some(call_mode),
    })
    .unwrap();
    bind["identity"]["project_root"] = json!(root);
    send_frame(
        stream,
        Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            channel as u64,
            serde_json::to_vec(&bind).unwrap(),
        )
        .unwrap(),
    )
    .await;
    expect_route_bind_ack(stream, channel as u64).await;
}

/// The daemon's one-way `module.draining` notice, the start of a restart.
async fn send_module_draining(stream: &mut tokio::net::TcpStream) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    send_frame(
        stream,
        Frame::build(
            FrameType::Push,
            control_flags(),
            0,
            0,
            0,
            serde_json::to_vec(
                &json!({"op":"module.draining","reason":"restart","deadline_ms":now_ms + 30_000}),
            )
            .unwrap(),
        )
        .unwrap(),
    )
    .await;
}

/// Answer every `scope.describe` AFT has asked so far: a scope in `live` is
/// live under its stamp, any other is not live.
pub(super) async fn answer_describes(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    live: &[&subc_protocol::scope::ScopeStamp],
) -> bool {
    inbox.collect_for(stream, Duration::from_millis(50)).await;
    let (describes, rest): (Vec<Frame>, Vec<Frame>) = std::mem::take(&mut inbox.frames)
        .into_iter()
        .partition(|frame| {
            frame.header.ty == FrameType::Request
                && frame.header.channel == 0
                && body(frame)["op"] == "scope.describe"
        });
    inbox.frames = rest;
    let asked = !describes.is_empty();
    for request in describes {
        let described = body(&request)["ref"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let stamp = live
            .iter()
            .find(|stamp| stamp.scope_ref == described)
            .map(|stamp| (*stamp).clone());
        let reply = subc_protocol::session::ModuleControlResponseToModule::ScopeDescribe {
            status: if stamp.is_some() {
                subc_protocol::scope::ScopeStatus::Live
            } else {
                subc_protocol::scope::ScopeStatus::NotLive
            },
            scope_epoch: stamp.as_ref().map(|stamp| stamp.scope_epoch),
            daemon_incarnation: "daemon-a".into(),
            owner_synced: true,
            owner_configured: true,
            scope: stamp,
        };
        send_frame(
            stream,
            Frame::build(
                FrameType::Response,
                control_flags(),
                0,
                0,
                request.header.corr,
                serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap(),
        )
        .await;
    }
    asked
}

/// The terminal frame answering `corr` on `channel`, answering every
/// `scope.describe` that arrives meanwhile.
pub(super) async fn reply_answering_describes(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    channel: u16,
    corr: u64,
    live: &[&subc_protocol::scope::ScopeStamp],
) -> Frame {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        answer_describes(stream, inbox, live).await;
        if let Some(at) = inbox.frames.iter().position(|frame| {
            frame.header.ty != FrameType::Push
                && frame.header.channel == channel
                && frame.header.corr == corr
        }) {
            return inbox.frames.remove(at);
        }
        assert!(
            Instant::now() < until,
            "no reply on {channel}/{corr}: {:?}",
            inbox.frames.iter().map(body).collect::<Vec<_>>()
        );
    }
}
