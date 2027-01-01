//! Real daemon frames and real shell processes exercise scope lifetime.

use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use subc_protocol::session::ModuleControlRequest;
use subc_protocol::{
    BindIdentity, Flags, Frame, FrameType, Principal, Priority, RouteTarget, PROTOCOL_VERSION,
};
use subc_transport::{
    authenticate_server,
    connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION},
    read_frame, write_frame, FrameIoError,
};
use tokio::{net::TcpListener, sync::mpsc};

#[path = "helpers/aft_binary.rs"]
mod aft_binary;

struct Daemon {
    root: PathBuf,
    child: Child,
    writer: tokio::net::tcp::OwnedWriteHalf,
    frames: mpsc::UnboundedReceiver<Frame>,
    reader: tokio::task::JoinHandle<()>,
    parked: VecDeque<Frame>,
    corr: u64,
    controls: Vec<(u64, String)>,
    stderr_path: PathBuf,
    frame_trace: Vec<String>,
    #[cfg(feature = "test-timing-hooks")]
    describe_clock: tempfile::TempDir,
}
impl Drop for Daemon {
    fn drop(&mut self) {
        self.reader.abort();
        let _ = self.child.kill();
        // A positive wait: a killed process is reaped quickly on Linux and
        // macOS, but hosted Windows runners can take several seconds to tear
        // one down. Only a daemon that never exits fails here.
        if let Err(reason) = wait_for_child_exit(&mut self.child, Duration::from_secs(30)) {
            if std::thread::panicking() {
                eprintln!("scope daemon cleanup failed: {reason}");
            } else {
                panic!("scope daemon cleanup failed: {reason}");
            }
        }
        if std::thread::panicking() {
            // Assertions outside reply() also need the control-frame history.
            eprintln!(
                "scope daemon sent/received frames:\n{}",
                self.frame_trace.join("\n")
            );
            while let Ok(frame) = self.frames.try_recv() {
                eprintln!(
                    "scope daemon unread frame at failure: type={:?} channel={} epoch={} corr={} body={}",
                    frame.header.ty,
                    frame.header.channel,
                    frame.header.epoch,
                    frame.header.corr,
                    String::from_utf8_lossy(&frame.body)
                );
            }
        }
        if std::thread::panicking() || std::env::var_os("AFT_TEST_SCOPE_DIAGNOSTICS").is_some() {
            eprintln!(
                "scope daemon stderr:\n{}",
                std::fs::read_to_string(&self.stderr_path)
                    .unwrap_or_else(|error| error.to_string())
            );
        }
    }
}
fn wait_for_child_exit(child: &mut Child, within: Duration) -> Result<(), String> {
    let until = std::time::Instant::now() + within;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Err(error) => return Err(format!("cannot reap daemon: {error}")),
            Ok(None) => {}
        }
        if std::time::Instant::now() >= until {
            return Err(format!("daemon did not exit within {within:?} after kill"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn daemon_cleanup_bounds_wait_even_if_kill_does_not_stop_the_child() {
    #[cfg(unix)]
    let mut child = Command::new("sh").args(["-c", "sleep 1"]).spawn().unwrap();
    #[cfg(windows)]
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 1"])
        .spawn()
        .unwrap();
    let result = wait_for_child_exit(&mut child, Duration::from_millis(30));
    let _ = child.kill();
    wait_for_child_exit(&mut child, Duration::from_secs(30)).unwrap();
    assert!(result
        .unwrap_err()
        .contains("daemon did not exit within 30ms after kill"));
}

#[cfg(all(target_os = "linux", feature = "test-hooks"))]
#[tokio::test]
async fn scope_fixture_reuses_prepared_linux_image() {
    use std::os::unix::fs::MetadataExt;

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("module");
    let _daemon = Daemon::spawn(&root, &[]).await;
    let images = scope_storage_root(&root).join("run/aft-images");
    let image = std::fs::read_dir(images).unwrap().next().unwrap().unwrap();
    let pin = image.path().join("aft");
    assert!(
        pin.metadata().unwrap().nlink() > 1,
        "the child published its own copy at {} instead of using the shared seed",
        pin.display(),
    );
}

fn flags() -> Flags {
    Flags::new(false, Priority::Interactive, false)
}
fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap_or(Value::Null)
}
fn stamp(owner: &str, epoch: u64) -> subc_protocol::scope::ScopeStamp {
    subc_protocol::scope::ScopeStamp::new(
        Principal::Reserved {
            module_id: owner.into(),
        },
        "same-ref",
        epoch,
        subc_protocol::scope::ScopeKind::Head,
    )
    .with_owner_authorized(true)
    .with_attributes(
        subc_protocol::scope::ScopeAttributes::new().with_agent_id(Some("head-agent".into())),
    )
}
fn sleep_command(seconds: u64) -> String {
    format!("sleep {seconds}")
}

fn scope_storage_root(root: &Path) -> PathBuf {
    root.join("data/cortexkit/aft")
}

fn startup_log_report(path: &Path) -> String {
    match path.metadata() {
        Ok(metadata) => format!(
            "{} ({} bytes):\n{}",
            path.display(),
            metadata.len(),
            std::fs::read_to_string(path).unwrap_or_else(|error| error.to_string()),
        ),
        Err(error) => format!("{} (size unavailable: {error})", path.display()),
    }
}

impl Daemon {
    async fn spawn(root: &Path, ops: &[&str]) -> Self {
        Self::spawn_with_scope_poll(root, ops, Some("500")).await
    }

    async fn spawn_with_scope_poll(root: &Path, ops: &[&str], poll_ms: Option<&str>) -> Self {
        Self::spawn_with_binary(root, ops, poll_ms, &aft_binary::aft_binary()).await
    }

    async fn spawn_with_binary(
        root: &Path,
        ops: &[&str],
        poll_ms: Option<&str>,
        binary: &Path,
    ) -> Self {
        let config = root.join("project/.cortexkit");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("aft.jsonc"),
            serde_json::to_vec(
                &json!({"indexes":{"callgraph":false,"trigram":false,"semantic":false}}),
            )
            .unwrap(),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connection = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: vec![0x42; subc_transport::KEY_LEN],
            daemon_id: [0x24; subc_transport::DAEMON_ID_LEN],
            pid: std::process::id(),
            daemon_ver: "scope-tests".into(),
        };
        let connection_path = root.join("connection.json");
        connection_file::write_atomic(&connection_path, &connection).unwrap();
        let mut command = Command::new(binary);
        let stderr_path = root.join("daemon.stderr");
        #[cfg(feature = "test-timing-hooks")]
        let describe_clock = tempfile::Builder::new()
            .prefix("describe-clock-")
            .tempdir_in(root)
            .unwrap();
        #[cfg(feature = "test-timing-hooks")]
        {
            command.env("AFT_TEST_SCOPE_DESCRIBE_CLOCK_DIR", describe_clock.path());
            if root.join("hold-sandbox-start").exists() {
                command.env("AFT_TEST_SANDBOX_START_GATE", root.join("sandbox-start"));
            }
        }
        command
            .current_dir(root)
            .arg("--subc")
            .arg(&connection_path)
            .env_remove("SUBC_MODULE_ID")
            .env_remove("SUBC_LAUNCH_NONCE")
            .env_remove("AFT_STORAGE_DIR")
            .env_remove("AFT_CACHE_DIR")
            .env("AFT_TEST_SUBC_STARTUP_TRACE", "1")
            .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
            .env("AFT_TEST_SCOPE_DESCRIBE_TIMEOUT_MS", "200")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&stderr_path).unwrap()));
        match poll_ms {
            Some(ms) => command.env("AFT_TEST_SCOPE_POLL_MS", ms),
            None => command.env_remove("AFT_TEST_SCOPE_POLL_MS"),
        };
        for (variable, directory) in [
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
            let path = root.join(directory);
            std::fs::create_dir_all(&path).unwrap();
            command.env(variable, path);
        }
        // Keep the full executable copy and flush out of each Linux child's
        // pre-attach path. The child still validates its private pin as usual.
        #[cfg(all(target_os = "linux", feature = "test-hooks"))]
        crate::test_helpers::subc_pin::prepare_within(&command, root)
            .expect("prepare scope fixture pin");
        let mut child = command.spawn().expect("spawn scope fixture AFT");
        let mut connected = false;
        let attached = async {
            // The fixture sends nothing until AFT connects. This deadline
            // leaves room for a slow launch but still fails a hung child.
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
                .await
                .map_err(|error| format!("waiting for TCP connection: {error}"))?
                .map_err(|error| format!("accepting TCP connection: {error}"))?;
            connected = true;
            authenticate_server(
                &mut socket,
                &[0x42; subc_transport::KEY_LEN],
                &[0x24; subc_transport::DAEMON_ID_LEN],
                "scope-tests",
                Duration::from_secs(30),
            )
            .await
            .map_err(|error| format!("authenticating TCP connection: {error}"))?;
            let hello = read_frame(&mut socket)
                .await
                .map_err(|error| format!("reading Hello: {error}"))?
                .ok_or("connection closed before Hello")?;
            if hello.header.ty != FrameType::Hello {
                return Err(format!("expected Hello, received {:?}", hello.header.ty));
            }
            let mut ack = aft_subc::testing::supported_service_ack();
            ack.subc_ops.extend(ops.iter().map(|op| (*op).into()));
            write_frame(
                &mut socket,
                &Frame::build(
                    FrameType::HelloAck,
                    flags(),
                    0,
                    0,
                    hello.header.corr,
                    serde_json::to_vec(&ack).unwrap(),
                )
                .unwrap(),
            )
            .await
            .map_err(|error| format!("sending HelloAck: {error}"))?;
            let ready_corr = aft_subc::testing::finish_service_startup(&mut socket, &hello).await;
            Ok((socket, ready_corr))
        }
        .await;
        let (socket, ready_corr) = attached.unwrap_or_else(|error| {
            let status = child.try_wait();
            let stderr =
                std::fs::read_to_string(&stderr_path).unwrap_or_else(|error| error.to_string());
            let log = scope_storage_root(root)
                .join("logs")
                .join(format!("aft-{}.log", child.id()));
            let log = startup_log_report(&log);
            let _ = child.kill();
            let cleanup = wait_for_child_exit(&mut child, Duration::from_secs(2));
            panic!(
                "module did not attach: {error}; TCP connection opened: {connected}; child status: {status:?}; cleanup: {cleanup:?}\n\
                 child stderr (including startup phases):\n{stderr}\nAFT log: {log}"
            );
        });
        let (mut read, writer) = socket.into_split();
        let (tx, frames) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Ok(Some(frame)) = read_frame(&mut read).await {
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        Self {
            root: root.into(),
            child,
            writer,
            frames,
            reader,
            parked: VecDeque::new(),
            corr: 100,
            controls: vec![(ready_corr, "catalog.update".into())],
            stderr_path,
            frame_trace: Vec::new(),
            #[cfg(feature = "test-timing-hooks")]
            describe_clock,
        }
    }
    async fn send(
        &mut self,
        ty: FrameType,
        channel: u16,
        epoch: u32,
        corr: u64,
        value: Option<Value>,
    ) {
        self.write(ty, channel, epoch, corr, value).await.unwrap();
    }
    /// Answers what the module asked on its own. A request read after the
    /// module ended has nobody left to take the answer.
    async fn answer_unless_gone(&mut self, ty: FrameType, corr: u64, value: Option<Value>) {
        let written = self.write(ty, 0, 0, corr, value).await;
        if self.child.try_wait().unwrap().is_none() {
            written.unwrap();
        }
    }
    async fn write(
        &mut self,
        ty: FrameType,
        channel: u16,
        epoch: u32,
        corr: u64,
        value: Option<Value>,
    ) -> Result<(), FrameIoError> {
        let bytes = value
            .map(|value| serde_json::to_vec(&value).unwrap())
            .unwrap_or_default();
        self.frame_trace.push(format!(
            "at_ms={} sent type={ty:?} channel={channel} epoch={epoch} corr={corr} body={}",
            aft::bash_background::persistence::unix_millis(),
            String::from_utf8_lossy(&bytes)
        ));
        write_frame(
            &mut self.writer,
            &Frame::build(ty, flags(), channel, epoch, corr, bytes).unwrap(),
        )
        .await
    }
    async fn next_matching(
        &mut self,
        within: Duration,
        matches: impl Fn(&Frame) -> bool,
    ) -> Option<Frame> {
        if let Some(index) = self.parked.iter().position(&matches) {
            return self.parked.remove(index);
        }
        let until = tokio::time::Instant::now() + within;
        loop {
            let frame = tokio::time::timeout_at(until, self.frames.recv())
                .await
                .ok()??;
            self.frame_trace.push(format!(
                "at_ms={} received type={:?} channel={} epoch={} corr={} body={}",
                aft::bash_background::persistence::unix_millis(),
                frame.header.ty,
                frame.header.channel,
                frame.header.epoch,
                frame.header.corr,
                String::from_utf8_lossy(&frame.body)
            ));
            if frame.header.ty == FrameType::Ping {
                self.answer_unless_gone(FrameType::Pong, frame.header.corr, None)
                    .await;
                continue;
            }
            if frame.header.ty == FrameType::Push {
                continue;
            }
            if frame.header.ty == FrameType::Request && frame.header.channel == 0 {
                let op = body(&frame)["op"].as_str().unwrap_or("").to_owned();
                self.controls.push((frame.header.corr, op.clone()));
                if op == "scope.watch" {
                    // This fixture isolates describe and polling. A refused
                    // watch exercises polling without pretending the op is absent.
                    self.answer_unless_gone(
                        FrameType::Error,
                        frame.header.corr,
                        Some(json!({"code":"busy","message":"watch temporarily unavailable"})),
                    )
                    .await;
                    continue;
                }
                if matches!(op.as_str(), "supervisor.live_roots" | "catalog.update") {
                    let response = if op == "supervisor.live_roots" {
                        json!({"op":"supervisor.live_roots","roots":[],"unknown_root_bindings":0,"total_bindings":0})
                    } else {
                        json!({"op":"catalog.update"})
                    };
                    self.answer_unless_gone(FrameType::Response, frame.header.corr, Some(response))
                        .await;
                    continue;
                }
            }
            if matches(&frame) {
                return Some(frame);
            }
            self.parked.push_back(frame);
        }
    }
    async fn bind(
        &mut self,
        channel: u16,
        bind_epoch: u32,
        principal: &str,
        scope: Option<subc_protocol::scope::ScopeStamp>,
        legacy: bool,
    ) {
        let session = format!("session-{channel}");
        self.bind_route(
            channel, bind_epoch, principal, scope, legacy, &session, !legacy,
        )
        .await;
    }
    /// `probe_ready` waits for aft.db through `late_results`; routes that may
    /// only call one operation (such as exact-read routes) skip that probe.
    #[allow(clippy::too_many_arguments)]
    async fn bind_route(
        &mut self,
        channel: u16,
        bind_epoch: u32,
        principal: &str,
        scope: Option<subc_protocol::scope::ScopeStamp>,
        legacy: bool,
        session: &str,
        probe_ready: bool,
    ) {
        self.corr += 1;
        let corr = self.corr;
        let bind = {
            let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
                route_channel: channel,
                epoch: bind_epoch,
                target: RouteTarget::ToolProvider {
                    module_id: "aft".into(),
                },
                identity: BindIdentity::new("runner", session),
                principal: Some(if principal == "direct" {
                    Principal::Direct
                } else {
                    Principal::Reserved {
                        module_id: principal.into(),
                    }
                }),
                consumer_capabilities: Some(vec!["elicitation".into()]),
                admission_facts: None,
                scope,
                role_versions: (!legacy)
                    .then(|| BTreeMap::from([("tool-provider".into(), "v1".into())])),
                call_mode: None,
            })
            .unwrap();
            aft::subc::stamp_bind_workdir_for_test(&mut bind, &self.root.join("project"));

            bind
        };
        self.send(
            FrameType::Request,
            0,
            0,
            corr,
            Some(serde_json::to_value(bind).unwrap()),
        )
        .await;
        let ack = self
            .next_matching(Duration::from_secs(15), |frame| {
                frame.header.channel == 0
                    && frame.header.corr == corr
                    && frame.header.ty != FrameType::Request
            })
            .await
            .expect("bind reply");
        assert_eq!(ack.header.ty, FrameType::Response, "{}", body(&ack));
        if probe_ready {
            // Bind acknowledgement precedes asynchronous aft.db opening.
            // late_results must become available before submitting shell calls;
            // this readiness probe consumes no call key or ledger row.
            let until = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let corr = self
                    .start(
                        channel,
                        bind_epoch,
                        json!({"name":"late_results","arguments":{}}),
                    )
                    .await;
                let ready = self.reply(channel, corr).await;
                if ready.header.ty == FrameType::Response {
                    break;
                }
                assert_eq!(
                    body(&ready)["code"],
                    "database_initializing",
                    "{}",
                    body(&ready)
                );
                assert!(tokio::time::Instant::now() < until);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    async fn start(&mut self, channel: u16, epoch: u32, request: Value) -> u64 {
        self.corr += 1;
        let corr = self.corr;
        self.send(FrameType::Request, channel, epoch, corr, Some(request))
            .await;
        corr
    }
    async fn reply(&mut self, channel: u16, corr: u64) -> Frame {
        self.next_matching(Duration::from_secs(15), |frame| {
            frame.header.channel == channel
                && frame.header.corr == corr
                && matches!(frame.header.ty, FrameType::Error | FrameType::Response)
        })
        .await
        .unwrap_or_else(|| panic!("terminal reply timed out for channel={channel} corr={corr}; all sent/received frames:\n{}\ndaemon stderr (including tail):\n{}",
            self.frame_trace.join("\n"), std::fs::read_to_string(&self.stderr_path).unwrap_or_else(|error| error.to_string())))
    }
    async fn call(&mut self, channel: u16, request: Value) -> Frame {
        let corr = self.start(channel, 1, request).await;
        self.reply(channel, corr).await
    }
    // The fixture's owner/carrier modules are absent from the first-party
    // allowlist. Untrusted callers require strict regardless of configured role
    // profiles, so Windows must refuse their shells before creating a task.
    async fn assert_windows_strict_refusal(&mut self, channel: u16, request: Value) {
        let corr = self.start(channel, 1, request).await;
        let first = self
            .next_matching(Duration::from_secs(10), |frame| {
                frame.header.channel == channel
                    && (frame.header.ty == FrameType::Request || frame.header.corr == corr)
            })
            .await
            .expect("strict shell returned neither a permission question nor a terminal reply");
        if first.header.ty == FrameType::Request {
            self.send(
                FrameType::Response,
                channel,
                first.header.epoch,
                first.header.corr,
                Some(json!({"decision":"allow"})),
            )
            .await;
        } else {
            self.parked.push_back(first);
        }
        let reply = self.reply(channel, corr).await;
        assert_eq!(reply.header.ty, FrameType::Response, "{}", body(&reply));
        assert_eq!(
            body(&reply),
            json!({
                "content":[{"type":"text","text":"The Windows sandbox launcher (aft-mxc-launch.exe) is missing next to aft.exe. Sandboxing is off. Install AFT from a release package to use it."}],
                "isError":true
            })
        );
        assert!(task_metadata(&self.root).is_empty());
    }
    async fn ask(&mut self, channel: u16) -> Frame {
        self.next_matching(Duration::from_secs(10), |frame| {
            frame.header.channel == channel && frame.header.ty == FrameType::Request
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "permission question; parked frames: {:?}",
                self.parked.iter().map(body).collect::<Vec<_>>()
            )
        })
    }
    async fn allow(&mut self, channel: u16) {
        let ask = self.ask(channel).await;
        self.send(
            FrameType::Response,
            channel,
            ask.header.epoch,
            ask.header.corr,
            Some(json!({"decision":"allow"})),
        )
        .await;
    }
    #[cfg(feature = "test-timing-hooks")]
    async fn describe(&mut self) -> Frame {
        self.next_matching(Duration::from_secs(3), |frame| {
            frame.header.channel == 0
                && frame.header.ty == FrameType::Request
                && body(frame)["op"] == "scope.describe"
        })
        .await
        .expect("scope.describe")
    }
    #[cfg(feature = "test-timing-hooks")]
    async fn answer(&mut self, request: &Frame, status: &str, synced: bool, epoch: u64) {
        self.send(FrameType::Response, 0, 0, request.header.corr, Some(json!({"op":"scope.describe", "status":status,"scope_epoch":epoch,"owner_synced":synced,"owner_configured":true,"daemon_incarnation":"test-daemon"}))).await;
    }
    #[cfg(feature = "test-timing-hooks")]
    async fn wait_describe_clock(&self, event: &str, corr: u64) {
        let path = self.describe_clock.path().join(format!("{event}-{corr}"));
        tokio::time::timeout(Duration::from_secs(30), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("scope describe clock did not report {event} for correlation {corr}")
        });
    }
    #[cfg(feature = "test-timing-hooks")]
    async fn expire_describe(&self, request: &Frame) {
        std::fs::write(
            self.describe_clock
                .path()
                .join(format!("expire-{}", request.header.corr)),
            b"expire",
        )
        .unwrap();
        self.wait_describe_clock("expired", request.header.corr)
            .await;
    }
    #[cfg(feature = "test-timing-hooks")]
    async fn answer_after_describe_budget(
        &mut self,
        request: &Frame,
        status: &str,
        synced: bool,
        epoch: u64,
    ) {
        // Keep the reply held until the old wall budget has actually elapsed,
        // even when process startup is fast. The correlation must remain live.
        self.wait_describe_clock("elapsed", request.header.corr)
            .await;
        self.answer(request, status, synced, epoch).await;
    }
    #[cfg(feature = "test-timing-hooks")]
    async fn goodbye(&mut self, channel: u16, epoch: u32) {
        self.send(FrameType::Goodbye, channel, epoch, 0, None).await;
    }
    async fn drain(&mut self) {
        self.send(FrameType::Push, 0, 0, 0, Some(json!({"op":"module.draining","reason":"restart","deadline_ms":aft::bash_background::persistence::unix_millis()+5000}))).await;
    }
    async fn status(&mut self, channel: u16, task: &str) -> String {
        let frame = self
            .call(
                channel,
                json!({"name":"bash_status","preset":"head","arguments":{"taskId":task}}),
            )
            .await;
        let value = body(&frame);
        value["content"][0]["text"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string())
    }
    async fn wait_status(&mut self, channel: u16, task: &str, expected: &str) -> String {
        let until = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let text = self.status(channel, task).await;
            if text.contains(expected) {
                return text;
            }
            assert!(
                tokio::time::Instant::now() < until,
                "expected {expected}: {text}"
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    #[cfg(feature = "test-timing-hooks")]
    async fn assert_foreign_task_is_concealed(&mut self, task: &str, session: &str) {
        // Direct is admitted for observation but differs from the Broca caller,
        // so this tests ownership concealment rather than an admission refusal.
        self.bind_route(90, 1, "direct", None, false, session, false)
            .await;
        let text = self.status(90, task).await;
        assert!(
            text.contains(&format!("background task not found: {task}")),
            "{text}"
        );
    }
}
fn shell(key: Option<&str>, background: bool, seconds: u64) -> Value {
    let mut call = json!({"name":"bash","preset":"head","arguments":{"command":sleep_command(seconds),"description":"Start the scope lifetime probe","background":background,"timeout":20000}});
    if let Some(key) = key {
        call["call_key"] = json!(key);
    }
    call
}

fn gated_shell(root: &Path, key: Option<&str>) -> Value {
    let mut call = shell(key, false, 15);
    let release = root
        .join("project/release")
        .display()
        .to_string()
        .replace('\\', "/");
    let command = crate::test_helpers::test_gate::gate(
        &format!("'{}'", release.replace('\'', "'\\''")),
        "sleep 0.05",
    );
    call["arguments"]["command"] = json!(command);
    call
}

#[tokio::test]
async fn drain_detaches_keyed_and_keyless_calls_and_retains_only_real_exit() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    if cfg!(windows) {
        daemon
            .bind(1, 1, "owner", Some(stamp("owner", 1)), false)
            .await;
        daemon
            .assert_windows_strict_refusal(1, gated_shell(&root, Some("drained")))
            .await;
        return;
    }
    // Broca's runner is admitted for shell observation in production. The
    // synthetic reserved:owner principal is not, even for its own task.
    daemon
        .bind(1, 1, "broca", Some(stamp("broca", 1)), false)
        .await;
    daemon.bind(2, 1, "direct", None, false).await;
    let mut keyed_call = gated_shell(&root, Some("drained"));
    let gate = keyed_call["arguments"]["command"].as_str().unwrap();
    keyed_call["arguments"]["command"] = json!(format!("{gate}; printf 'command finished'"));
    let keyed = daemon.start(1, 1, keyed_call).await;
    let plain = daemon.start(2, 1, gated_shell(&root, None)).await;
    let (_, keyed_task) = running_task(&mut daemon, 1, keyed).await;
    let (_, plain_task) = running_task(&mut daemon, 2, plain).await;
    let tasks = [
        keyed_task["task_id"].as_str().unwrap(),
        plain_task["task_id"].as_str().unwrap(),
    ];
    daemon.drain().await;
    for ((channel, corr), task) in [(1, keyed), (2, plain)].into_iter().zip(tasks) {
        let reply = daemon.reply(channel, corr).await;
        let response = body(&reply);
        assert_eq!(reply.header.ty, FrameType::Response, "{response}");
        assert_eq!(response["isError"], false, "{response}");
        assert!(response.get("held").is_none(), "{response}");
        assert_eq!(response["content"][0]["type"], "text", "{response}");
        let message = response["content"][0]["text"].as_str().unwrap();
        assert!(
            message.starts_with(&format!(
                "call detached; command still running in the background as {task}. "
            )) && message.contains(&format!("bash_status({{ taskId: \"{task}\" }})"))
                && message.contains("\nDetached because AFT is restarting."),
            "{response}"
        );
        // A direct route keeps the structured launch result; Broca gets text only.
        if channel == 2 {
            let launch = &response["structuredContent"];
            assert_eq!(launch["task_id"], task, "{response}");
            assert_eq!(launch["status"], "running", "{response}");
            assert_eq!(launch["output"], message, "{response}");
            assert_eq!(launch["mode"], "pipes", "{response}");
        }
    }
    for (index, task) in tasks.iter().enumerate() {
        let records = task_metadata(&root);
        let record = &records
            .iter()
            .find(|(_, record)| record["task_id"] == *task)
            .unwrap()
            .1;
        assert_eq!(record["status"], "running", "{record}");
        assert_eq!(
            record["launching_identity"],
            json!({
                "principal": if index == 0 { "reserved:broca" } else { "direct" },
                "harness": "runner", "session": format!("session-{}", index + 1),
            }),
            "{record}"
        );
    }
    assert!(daemon
        .next_matching(Duration::from_millis(100), |frame| frame.header.ty
            == FrameType::Request
            && frame.header.channel == 0)
        .await
        .is_none());
    std::fs::write(root.join("project/release"), "release").unwrap();
    drop(daemon);
    let mut daemon = Daemon::spawn(&root, &[]).await;
    daemon
        .bind(1, 1, "broca", Some(stamp("broca", 1)), false)
        .await;
    daemon.bind(2, 1, "direct", None, false).await;
    daemon
        .bind(3, 1, "broca", Some(stamp("broca", 1)), false)
        .await;
    for (index, task) in tasks.iter().enumerate() {
        daemon
            .wait_status(index as u16 + 1, task, "completed (exit 0)")
            .await;
    }
    daemon
        .bind_route(4, 1, "direct", None, false, "session-1", true)
        .await;
    let foreign = body(
        &daemon
            .call(
                4,
                json!({
                    "name":"bash_status", "preset":"head", "arguments":{"taskId":tasks[0]},
                }),
            )
            .await,
    );
    assert!(
        foreign["isError"] == true
            && foreign
                .to_string()
                .contains(&format!("background task not found: {}", tasks[0])),
        "{foreign}"
    );
    let page = body(
        &daemon
            .call(3, json!({"name":"late_results","arguments":{}}))
            .await,
    );
    assert_eq!(page["entries"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["entries"][0]["call_key"], "drained");
    assert_eq!(page["entries"][0]["kind"], "result");
    assert!(
        page["entries"][0]["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("command finished")),
        "{page}"
    );
    daemon
        .call(
            3,
            json!({"name":"late_results.ack","arguments":{"through":page["cursor"]}}),
        )
        .await;
    let page = body(
        &daemon
            .call(3, json!({"name":"late_results","arguments":{}}))
            .await,
    );
    assert_eq!(page["entries"], json!([]));
}

fn task_metadata(root: &Path) -> Vec<(PathBuf, Value)> {
    fn visit(directory: &Path, out: &mut Vec<(PathBuf, Value)>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                visit(&path, out);
            } else if path.file_name().and_then(|name| name.to_str()) == Some("metadata.json") {
                if let Ok(bytes) = std::fs::read(&path) {
                    if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                        out.push((path, value));
                    }
                }
            }
        }
    }
    let mut tasks = vec![];
    visit(root, &mut tasks);
    tasks
}
async fn running_task(daemon: &mut Daemon, channel: u16, corr: u64) -> (PathBuf, Value) {
    let session = format!("session-{channel}");
    let until = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(task) = task_metadata(&daemon.root)
            .into_iter()
            .find(|(_, task)| task["session_id"] == session && task["status"] == "running")
        {
            return task;
        }
        assert!(
            tokio::time::Instant::now() < until,
            "running task for {session} never persisted: {:?}",
            task_metadata(&daemon.root)
        );
        // A refused command has no task record. Read its terminal reply rather
        // than polling the filesystem until a generic startup timeout hides it.
        if let Some(reply) = daemon
            .next_matching(Duration::from_millis(20), |frame| {
                frame.header.channel == channel
                    && frame.header.corr == corr
                    && (frame.header.ty == FrameType::Error
                        || (frame.header.ty == FrameType::Response
                            && body(frame)["isError"] == true))
            })
            .await
        {
            panic!("shell task never started for {session}: {}", body(&reply));
        }
    }
}

#[tokio::test]
#[should_panic(expected = "shell task never started for session-1: {\"code\":\"invalid_request\"")]
async fn refused_shell_start_fails_fast_with_the_terminal_reason() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &[]).await;
    daemon.bind(1, 1, "direct", None, false).await;
    let mut request = shell(None, false, 15);
    request["arguments"]["env"] = json!({"PATH":"blocked"});
    let corr = daemon.start(1, 1, request).await;
    // The refusal must arrive as its own terminal reply, well before the 15 s
    // startup timeout; 10 s keeps that proof while a loaded macOS runner, which
    // took over 2 s, still fits.
    tokio::time::timeout(Duration::from_secs(10), running_task(&mut daemon, 1, corr))
        .await
        .expect("startup refusal was ignored instead of reporting its terminal reason");
}

#[tokio::test]
#[should_panic(expected = "\"isError\":true")]
async fn refused_untrusted_shell_start_fails_fast_with_the_text_error() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &[]).await;
    daemon
        .bind(1, 1, "owner", Some(stamp("owner", 1)), false)
        .await;
    let mut request = shell(Some("refused-text"), false, 15);
    request["arguments"]["workdir"] = json!(root.join("missing-workdir"));
    let corr = daemon.start(1, 1, request).await;
    daemon.allow(1).await;
    tokio::time::timeout(Duration::from_secs(30), running_task(&mut daemon, 1, corr))
        .await
        .expect("text-only shell refusal was ignored instead of reporting its terminal reason");
}

#[cfg(windows)]
#[tokio::test]
async fn first_party_worker_bash_defaults_to_off_without_a_windows_launcher() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    // AFT looks beside its executable for the Windows sandbox launcher. Use a
    // private copy so a launcher in the build directory cannot change the default.
    let binary = directory.path().join("aft.exe");
    std::fs::copy(aft_binary::aft_binary(), &binary).unwrap();
    let settings = root.join("config/cortexkit");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(
        settings.join("aft.jsonc"),
        serde_json::to_vec(&json!({
            "indexes":{"callgraph":false,"trigram":false,"semantic":false},
            // With no sandbox, AFT may answer `cat` with its own read tool;
            // turn rewrites off so both commands reach the shell.
            "bash":{"rewrite":false}
        }))
        .unwrap(),
    )
    .unwrap();
    let mut daemon = Daemon::spawn_with_binary(&root, &[], Some("500"), &binary).await;
    std::fs::write(root.join("project/worker-proof.txt"), "worker-ran").unwrap();
    let scope = serde_json::from_value(json!({
        "owner": {"kind":"reserved","module_id":"prefrontal"},
        "ref":"worker-scope", "scope_epoch":1, "kind":"worker",
        "parent": {"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":"head-scope","scope_epoch":1},
        "owner_authorized":true
    })).unwrap();
    daemon.bind(1, 1, "broca", Some(scope), false).await;
    for command in ["echo worker-ran", "cat worker-proof.txt"] {
        let reply = daemon
            .call(1, json!({"name":"bash","preset":"worker","arguments":{"command":command,"description":"Check the worker shell policy","compressed":false,"timeout":10000}}))
            .await;
        assert_eq!(reply.header.ty, FrameType::Response, "{}", body(&reply));
        let output = body(&reply);
        assert_eq!(output["isError"], false, "{output}");
        let text = output["content"][0]["text"].as_str().unwrap();
        assert!(text.lines().any(|line| line == "worker-ran"), "{output}");
        assert_eq!(
            text.lines().find(|line| line.starts_with("sandbox:")),
            Some("sandbox: profile=off unenforced=[operator gh fence: unenforced (no OS sandbox)]"),
            "{output}"
        );
    }
    assert_eq!(
        task_metadata(&root).len(),
        2,
        "bash must execute, not rewrite"
    );
}

#[cfg(feature = "test-timing-hooks")]
#[tokio::test]
async fn goodbye_ended_kills_exact_owner_and_refuses_prepared_call() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    daemon
        .bind(
            1,
            1,
            if cfg!(windows) { "owner-a" } else { "broca" },
            Some(stamp("owner-a", 1)),
            false,
        )
        .await;
    daemon
        .bind(2, 1, "owner-b", Some(stamp("owner-b", 1)), false)
        .await;
    daemon
        .bind(3, 1, "owner-a", Some(stamp("owner-a", 1)), false)
        .await;
    if cfg!(windows) {
        daemon
            .assert_windows_strict_refusal(1, shell(Some("first"), false, 15))
            .await;
        daemon
            .assert_windows_strict_refusal(2, shell(Some("other"), true, 15))
            .await;
        return;
    }
    let _first = daemon.start(1, 1, shell(Some("first"), false, 15)).await;
    let _other = daemon.start(2, 1, shell(Some("other"), true, 15)).await;
    daemon.allow(2).await;
    let first = running_task(&mut daemon, 1, _first).await.1;
    assert_eq!(
        first["launching_identity"],
        json!({
            "principal":"reserved:broca", "harness":"runner", "session":"session-1",
        })
    );
    let other = running_task(&mut daemon, 2, _other).await.1;
    assert_eq!(first["scope"]["owner"]["module_id"], "owner-a");
    let held = daemon.start(3, 1, shell(Some("prepared"), false, 15)).await;
    daemon.ask(3).await;
    daemon.goodbye(1, 1).await;
    let describe = daemon.describe().await;
    assert_eq!(body(&describe)["owner"]["module_id"], "owner-a");
    daemon.answer(&describe, "ended", true, 1).await;
    let refused = body(&daemon.reply(3, held).await);
    assert_eq!(refused["code"], "not_started", "{refused}");
    assert_eq!(refused["detail"]["reason"], "scope_ended");
    let withdraw = body(
        &daemon
            .call(
                3,
                json!({"name":"tool.withdraw","arguments":{"call_key":"prepared"}}),
            )
            .await,
    );
    assert_eq!(withdraw, json!({"answer":"refused","reason":"scope_ended"}));
    let task = first["task_id"].as_str().unwrap();
    daemon
        .bind(4, 1, "owner-a", Some(stamp("owner-a", 1)), false)
        .await;
    // The scope owner remains owner-a; the task's caller remains Broca even
    // when a new channel epoch is bound to read the revoked task.
    daemon
        .bind(1, 2, "broca", Some(stamp("owner-a", 1)), false)
        .await;
    let corr = daemon
        .start(
            1,
            2,
            json!({"name":"bash_status","preset":"head","arguments":{"taskId":task}}),
        )
        .await;
    let status = body(&daemon.reply(1, corr).await).to_string();
    assert!(
        status.contains("killed") && status.contains("scope revoked"),
        "{status}"
    );
    // The legacy wire renders the reason as text; the persisted record keeps
    // the machine code that distinguishes a scope end from another kill.
    let revoked = task_metadata(&root)
        .into_iter()
        .find(|(_, record)| record["task_id"] == task)
        .unwrap()
        .1;
    assert_eq!(revoked["status_reason"], "scope_revoked");
    daemon
        .assert_foreign_task_is_concealed(task, "session-1")
        .await;
    assert_eq!(
        task_metadata(&root)
            .iter()
            .find(|(_, task)| task["task_id"] == other["task_id"])
            .unwrap()
            .1["status"],
        "running"
    );
    daemon.send(FrameType::Cancel, 2, 1, _other, None).await;
    assert_eq!(body(&daemon.reply(2, _other).await)["code"], "cancelled");
}

#[cfg(feature = "test-timing-hooks")]
#[tokio::test]
async fn nondefinitive_answers_retry_without_killing_and_detached_result_is_once() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    daemon
        .bind(1, 1, "carrier", Some(stamp("owner", 1)), false)
        .await;
    if cfg!(windows) {
        daemon
            .assert_windows_strict_refusal(1, gated_shell(&root, Some("natural")))
            .await;
        return;
    }
    let corr = daemon
        .start(1, 1, gated_shell(&root, Some("natural")))
        .await;
    daemon.allow(1).await;
    let task = running_task(&mut daemon, 1, corr).await.1;
    daemon
        .bind(2, 1, "owner", Some(stamp("owner", 1)), false)
        .await;
    daemon
        .bind(3, 1, "carrier", Some(stamp("owner", 1)), false)
        .await;
    daemon.goodbye(1, 1).await;
    let query = daemon.describe().await;
    daemon.answer(&query, "not_live", false, 1).await;
    let query = daemon.describe().await;
    daemon
        .send(
            FrameType::Error,
            0,
            0,
            query.header.corr,
            Some(json!({"code":"busy","message":"not definitive"})),
        )
        .await;
    let timed_out = daemon.describe().await;
    daemon.expire_describe(&timed_out).await;
    // An expired request holds work; even its late Ended reply must not kill it.
    daemon.answer(&timed_out, "ended", true, 1).await;
    let retry = daemon.describe().await;
    assert_ne!(timed_out.header.corr, retry.header.corr);
    daemon.answer(&retry, "live", true, 2).await;
    assert_eq!(
        task_metadata(&root)
            .iter()
            .find(|(_, value)| value["task_id"] == task["task_id"])
            .unwrap()
            .1["status"],
        "running"
    );
    std::fs::write(root.join("project/release"), "release").unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(8);
    let page = loop {
        let page = body(
            &daemon
                .call(3, json!({"name":"late_results","arguments":{}}))
                .await,
        );
        if !page["entries"].as_array().unwrap().is_empty() {
            break page;
        }
        assert!(
            tokio::time::Instant::now() < until,
            "late result never arrived: {page}, tasks={:?}",
            task_metadata(&root)
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    assert_eq!(page["entries"].as_array().unwrap().len(), 1);
    assert_eq!(page["entries"][0]["call_key"], "natural");
    assert_eq!(page["entries"][0]["kind"], "result");
    assert_eq!(page["entries"][0]["custodian"], "reserved:carrier");
    // The module named "carrier" is not in AFT's trusted consumer list,
    // so its wire result omits structured status. Empty command output
    // renders only the task marker; the persisted task record proves the exit.
    let completed = task_metadata(&root)
        .into_iter()
        .find(|(_, record)| record["task_id"] == task["task_id"])
        .unwrap()
        .1;
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["exit_code"], 0);
    let owner = body(
        &daemon
            .call(2, json!({"name":"late_results","arguments":{}}))
            .await,
    );
    assert_eq!(owner["entries"], json!([]));
    let ack = daemon
        .call(
            3,
            json!({"name":"late_results.ack","arguments":{"through":page["cursor"]}}),
        )
        .await;
    assert_eq!(ack.header.ty, FrameType::Response);
    assert_eq!(body(&ack), json!({}));
    assert_eq!(
        body(
            &daemon
                .call(3, json!({"name":"late_results","arguments":{}}))
                .await
        )["entries"],
        json!([])
    );
}

#[cfg(feature = "test-timing-hooks")]
#[tokio::test]
async fn rebind_live_epoch_move_survives_then_old_answer_spares_new_epoch() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(
        &root,
        &["scope.describe", "catalog.update", "supervisor.live_roots"],
    )
    .await;
    daemon
        .bind(1, 1, "owner", Some(stamp("owner", 1)), false)
        .await;
    if cfg!(windows) {
        daemon
            .assert_windows_strict_refusal(1, shell(Some("old"), false, 15))
            .await;
        return;
    }
    let corr = daemon.start(1, 1, shell(Some("old"), false, 15)).await;
    daemon.allow(1).await;
    let old = running_task(&mut daemon, 1, corr).await.1;
    daemon
        .bind(1, 2, "owner", Some(stamp("owner", 2)), false)
        .await;
    let poll = daemon.describe().await;
    daemon.answer(&poll, "live", true, 2).await;
    assert_eq!(
        task_metadata(&root)
            .iter()
            .find(|(_, task)| task["task_id"] == old["task_id"])
            .unwrap()
            .1["status"],
        "running"
    );
    let poll = daemon.describe().await;
    let current = daemon.start(1, 2, shell(Some("new"), true, 15)).await;
    daemon.allow(1).await;
    let until = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if task_metadata(&root)
            .iter()
            .any(|(_, task)| task["scope"]["scope_epoch"] == 2 && task["status"] == "running")
        {
            break;
        }
        assert!(tokio::time::Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    daemon
        .answer_after_describe_budget(&poll, "ended", true, 1)
        .await;
    let until = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if task_metadata(&root)
            .iter()
            .any(|(_, task)| task["task_id"] == old["task_id"] && task["status"] == "killed")
        {
            break;
        }
        assert!(tokio::time::Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let tasks = task_metadata(&root);
    let new = &tasks
        .iter()
        .find(|(_, task)| task["scope"]["scope_epoch"] == 2)
        .unwrap()
        .1;
    assert_eq!(new["status"], "running");
    assert_eq!(
        tasks
            .iter()
            .find(|(_, task)| task["task_id"] == old["task_id"])
            .unwrap()
            .1["status_reason"],
        "scope_revoked"
    );
    let mut corrs = std::collections::HashSet::new();
    for (corr, _) in &daemon.controls {
        assert!(
            corrs.insert(corr),
            "control corr reused: {:?}",
            daemon.controls
        );
    }
    assert!(daemon.controls.iter().any(|(_, op)| op == "catalog.update"));
    daemon.send(FrameType::Cancel, 1, 2, current, None).await;
    assert_eq!(body(&daemon.reply(1, current).await)["code"], "cancelled");
}

#[cfg(feature = "test-timing-hooks")]
#[tokio::test]
async fn goodbye_without_tasks_sends_no_describe() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &[]).await;
    daemon
        .bind(1, 1, "owner", Some(stamp("owner", 1)), false)
        .await;
    daemon.goodbye(1, 1).await;
    assert!(daemon
        .next_matching(Duration::from_millis(700), |frame| frame.header.ty
            == FrameType::Request
            && frame.header.channel == 0
            && body(frame)["op"] == "scope.describe")
        .await
        .is_none());
}

#[cfg(feature = "test-timing-hooks")]
#[tokio::test]
async fn restart_recovers_stamped_task_and_polls_only_after_interval() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    daemon
        .bind(
            1,
            1,
            if cfg!(windows) { "owner" } else { "broca" },
            Some(stamp("owner", 1)),
            false,
        )
        .await;
    let marker = root.join("project/started");
    let mut call = gated_shell(&root, Some("recovered"));
    call["arguments"]["timeout"] = json!(120000);
    if cfg!(windows) {
        daemon.assert_windows_strict_refusal(1, call).await;
        return;
    }
    let signal = format!(
        "printf ready > '{}'",
        marker
            .display()
            .to_string()
            .replace('\\', "/")
            .replace('\'', "'\\''")
    );
    call["arguments"]["command"] = json!(format!(
        "{signal}; {}",
        call["arguments"]["command"].as_str().unwrap()
    ));
    let corr = daemon.start(1, 1, call).await;
    let task = running_task(&mut daemon, 1, corr).await.1;
    assert_eq!(
        task["launching_identity"],
        json!({
            "principal":"reserved:broca", "harness":"runner", "session":"session-1",
        })
    );
    // A running metadata record can precede wrapper startup. Wait for the
    // command itself, and gate its exit so restart latency cannot finish it.
    let until = tokio::time::Instant::now() + Duration::from_secs(15);
    while !marker.exists() {
        assert!(
            tokio::time::Instant::now() < until,
            "recovery command never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(daemon);
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    // A new scope epoch is a rebind, not a new caller. Preserve the principal,
    // harness and session while the stamped work epoch advances.
    daemon
        .bind(1, 1, "broca", Some(stamp("owner", 2)), false)
        .await;
    // Opening aft.db does not acknowledge restoration of task records
    // into the registry. Await bash_status confirming the live command.
    daemon
        .wait_status(1, task["task_id"].as_str().unwrap(), "running")
        .await;
    let restored = task_metadata(&root)
        .into_iter()
        .find(|(_, record)| record["task_id"] == task["task_id"])
        .unwrap()
        .1;
    assert_eq!(restored["launching_identity"], task["launching_identity"]);
    daemon
        .assert_foreign_task_is_concealed(task["task_id"].as_str().unwrap(), "session-1")
        .await;
    let poll = daemon.describe().await;
    daemon.answer(&poll, "not_live", true, 1).await;
    let status = daemon
        .wait_status(1, task["task_id"].as_str().unwrap(), "killed")
        .await;
    assert!(status.contains("scope revoked"), "{status}");
}

#[tokio::test]
async fn explicit_cancel_kills_while_keyless_and_legacy_create_no_ledger_rows() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &[]).await;
    daemon.bind(1, 1, "direct", None, false).await;
    daemon.bind(2, 1, "direct", None, true).await;
    let cancel = daemon.start(1, 1, shell(None, false, 15)).await;
    let task = running_task(&mut daemon, 1, cancel).await.1;
    let child = task["child_pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .and_then(aft::bash_background::process::ProcessIdentity::of);
    daemon.send(FrameType::Cancel, 1, 1, cancel, None).await;
    assert_eq!(body(&daemon.reply(1, cancel).await)["code"], "cancelled");
    daemon
        .wait_status(1, task["task_id"].as_str().unwrap(), "killed")
        .await;
    // The cancellation reply and terminal status can arrive before OS exit.
    if let Some(child) = child {
        use aft::bash_background::process::ProcessIdentity;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while ProcessIdentity::of(child.pid).is_some_and(|current| child.same_process(&current)) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "cancelled bash child did not exit: {child:?}"
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
    let legacy = daemon.call(2, shell(Some("legacy-key"), true, 1)).await;
    let launch = body(&legacy);
    assert_eq!(legacy.header.ty, FrameType::Response, "{launch}");
    let task_id = launch["structuredContent"]["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("legacy bash did not launch a task: {launch}"));
    daemon.wait_status(2, task_id, "completed (exit 0)").await;
    drop(daemon);
    fn database(path: &Path) -> Option<PathBuf> {
        for entry in std::fs::read_dir(path).ok()? {
            let path = entry.ok()?.path();
            if path.is_dir() {
                if let Some(found) = database(&path) {
                    return Some(found);
                }
            } else if path.file_name().is_some_and(|name| name == "aft.db") {
                return Some(path);
            }
        }
        None
    }
    let conn = rusqlite::Connection::open(database(&root).unwrap()).unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM call_ledger", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[cfg(all(windows, feature = "test-timing-hooks"))]
#[tokio::test]
async fn powershell_scope_route_refuses_unenforced_strict_before_start() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    daemon
        .bind(1, 1, "owner", Some(stamp("owner", 1)), false)
        .await;
    let mut request = shell(Some("powershell"), true, 15);
    request["name"] = json!("powershell");
    request["arguments"]["command"] = json!("Start-Sleep -Seconds 15");
    daemon.assert_windows_strict_refusal(1, request).await;
}

#[cfg(feature = "test-timing-hooks")]
#[tokio::test]
async fn connection_loss_detaches_without_queueing_or_killing() {
    use tokio::io::AsyncWriteExt;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    daemon
        .bind(
            1,
            1,
            if cfg!(windows) { "owner" } else { "broca" },
            Some(stamp("owner", 1)),
            false,
        )
        .await;
    if cfg!(windows) {
        daemon
            .assert_windows_strict_refusal(1, shell(Some("lost"), false, 15))
            .await;
        return;
    }
    let corr = daemon.start(1, 1, shell(Some("lost"), false, 15)).await;
    let task = running_task(&mut daemon, 1, corr).await.1;
    assert_eq!(
        task["launching_identity"],
        json!({
            "principal":"reserved:broca", "harness":"runner", "session":"session-1",
        })
    );
    let describes_lost_scope = |frame: &Frame| {
        if frame.header.ty != FrameType::Request || frame.header.channel != 0 {
            return false;
        }
        let query = body(frame);
        query["op"] == "scope.describe" && query["ref"] == "same-ref"
    };
    // Already received frames cannot have been triggered by the EOF below.
    while daemon.frames.try_recv().is_ok() {}
    daemon.writer.shutdown().await.unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(15);
    while daemon.child.try_wait().unwrap().is_none() {
        assert!(
            tokio::time::Instant::now() < until,
            "module did not finish connection-loss shutdown"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        daemon.controls.iter().all(|(_, op)| op != "scope.describe"),
        "unexpected scope query before EOF: {:?}",
        daemon.controls
    );
    assert!(daemon
        .next_matching(Duration::from_millis(700), describes_lost_scope)
        .await
        .is_none());
    assert_eq!(task_metadata(&root)[0].1["status"], "running");
    drop(daemon);
    // The fast fixture poll can query restored work before its route is bound.
    // Use production timing so this window tests queued work, not periodic polling.
    let mut daemon = Daemon::spawn_with_scope_poll(&root, &["scope.describe"], None).await;
    daemon
        .bind(1, 1, "broca", Some(stamp("owner", 1)), false)
        .await;
    assert!(daemon
        .status(1, task["task_id"].as_str().unwrap())
        .await
        .contains("running"));
    daemon
        .assert_foreign_task_is_concealed(task["task_id"].as_str().unwrap(), "session-1")
        .await;
    assert!(daemon
        .next_matching(Duration::from_millis(700), describes_lost_scope)
        .await
        .is_none());
    daemon
        .call(
            1,
            json!({"name":"bash_kill","preset":"head","arguments":{"taskId":task["task_id"]}}),
        )
        .await;
}

#[cfg(all(feature = "test-timing-hooks", unix))]
#[tokio::test]
async fn connection_loss_preserves_pin_until_delayed_sandbox_and_shim_run() {
    use tokio::io::AsyncWriteExt;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    std::fs::create_dir_all(&root).unwrap();
    let user_config_dir = root.join("config/cortexkit");
    std::fs::create_dir_all(&user_config_dir).unwrap();
    std::fs::write(
        user_config_dir.join("aft.jsonc"),
        br#"{"github":{"shim":true}}"#,
    )
    .unwrap();
    std::fs::write(root.join("hold-sandbox-start"), b"hold").unwrap();
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    // Broca is admitted for observation. Select strict explicitly so the head
    // fixture still exercises the delayed native launcher rather than bypassing it.
    std::fs::write(
        root.join("project/.cortexkit/aft.jsonc"),
        serde_json::to_vec(&json!({
            "indexes":{"callgraph":false,"trigram":false,"semantic":false},
            "sandbox":{"profile":{"head":"strict"}},
        }))
        .unwrap(),
    )
    .unwrap();
    daemon
        .bind(1, 1, "broca", Some(stamp("owner", 1)), false)
        .await;
    let mut request = gated_shell(&root, Some("delayed-sandbox"));
    request["arguments"]["command"] = json!(format!(
        "gh --shim-version > shim-version; printf started > started; {}",
        request["arguments"]["command"].as_str().unwrap()
    ));
    let corr = daemon.start(1, 1, request).await;
    let task = running_task(&mut daemon, 1, corr).await.1;
    assert_eq!(
        task["launching_identity"],
        json!({
            "principal":"reserved:broca", "harness":"runner", "session":"session-1",
        })
    );
    assert_eq!(task["sandbox_native"], true, "{task}");
    let until = tokio::time::Instant::now() + Duration::from_secs(15);
    while !root.join("sandbox-start.ready").exists() {
        assert!(
            tokio::time::Instant::now() < until,
            "sandbox never reached the start gate"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!root.join("project/started").exists());
    daemon.writer.shutdown().await.unwrap();
    daemon.reader.abort();
    while daemon.child.try_wait().unwrap().is_none() {
        assert!(
            tokio::time::Instant::now() < until,
            "module did not exit at the start gate"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let run = scope_storage_root(&root).join("run");
    // Exit removes the daemon's owner directory, not Linux's shared image.
    assert!(!std::fs::read_dir(&run).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("aft-pinned-")));
    #[cfg(target_os = "linux")]
    assert!(run.join("aft-images").is_dir());
    std::fs::write(root.join("sandbox-start"), b"run").unwrap();
    while !root.join("project/started").exists() {
        assert!(
            tokio::time::Instant::now() < until,
            "detached sandbox never started after its daemon exited: {:?}",
            task_metadata(&root)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let shim = std::fs::read_to_string(root.join("project/shim-version")).unwrap();
    assert!(
        shim.contains("\"shim_version\""),
        "startup shim was lost: {shim}"
    );
    drop(daemon);
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    daemon
        .bind(1, 1, "broca", Some(stamp("owner", 1)), false)
        .await;
    assert!(daemon
        .status(1, task["task_id"].as_str().unwrap())
        .await
        .contains("running"));
    daemon
        .assert_foreign_task_is_concealed(task["task_id"].as_str().unwrap(), "session-1")
        .await;
    daemon
        .call(
            1,
            json!({"name":"bash_kill","preset":"head","arguments":{"taskId":task["task_id"]}}),
        )
        .await;
}

// Basal reads exact files over an ordinary tool-provider/v1 route to AFT,
// carrying either the head's scope or its `flow-read/` child, sending the
// flat `{"op":"file.read_exact","path":...}` body rather
// than a `{name, arguments, call_key}` tool-call envelope.
fn flow_owner() -> Principal {
    Principal::Reserved {
        module_id: "prefrontal".into(),
    }
}
fn flow_head_stamp() -> subc_protocol::scope::ScopeStamp {
    subc_protocol::scope::ScopeStamp::new(
        flow_owner(),
        "head",
        7,
        subc_protocol::scope::ScopeKind::Head,
    )
    .with_owner_authorized(true)
}
fn flow_read_stamp() -> subc_protocol::scope::ScopeStamp {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    subc_protocol::scope::ScopeStamp::new(
        flow_owner(),
        "flow-read/call-1",
        1,
        subc_protocol::scope::ScopeKind::Ephemeral,
    )
    .with_owner_authorized(true)
    .with_expires_at_ms(Some(now + 60_000))
    .with_parent(Some(subc_protocol::scope::ScopeParent::new(
        flow_owner(),
        "head",
        7,
    )))
}

#[tokio::test]
async fn flow_read_scope_on_tool_provider_v1_route_returns_exact_bytes() {
    exact_flow_bytes(flow_read_stamp(), false).await;
}

#[tokio::test]
async fn flow_read_head_scope_on_tool_provider_v1_route_is_exact_read_only() {
    exact_flow_bytes(flow_head_stamp(), true).await;
}

async fn exact_flow_bytes(carrier: subc_protocol::scope::ScopeStamp, check_read_only: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    std::fs::write(root.join("project/flow-script.txt"), b"abc").unwrap();
    daemon
        .bind_route(
            1,
            1,
            "direct",
            Some(flow_head_stamp()),
            false,
            "head-session",
            true,
        )
        .await;
    // The read checks the head's stored policy, which is registered after the
    // bind is acknowledged. Nothing here orders that registration before the
    // read: the read itself must wait for it.
    daemon
        .bind_route(2, 1, "basal", Some(carrier), false, "head-session", false)
        .await;
    if check_read_only {
        for request in [
            json!({"op":"tool.call","name":"read","preset":"head","arguments":{"path":"flow-script.txt"}}),
            json!({"op":cortexkit_role_tool_display::DISPLAY_READ}),
        ] {
            let refused = daemon.call(2, request).await;
            assert_eq!(refused.header.ty, FrameType::Error, "{}", body(&refused));
            assert_eq!(body(&refused)["code"], "file_read_exact_route_not_admitted");
            assert_eq!(body(&refused)["message"], "Route not admitted: operation.");
        }
    }
    let corr = daemon
        .start(
            2,
            1,
            json!({"op":"file.read_exact","path":"flow-script.txt"}),
        )
        .await;
    // AFT confirms the parent head scope is live with the daemon before reading.
    let describe = daemon
        .next_matching(Duration::from_secs(10), |frame| {
            frame.header.channel == 0
                && frame.header.ty == FrameType::Request
                && body(frame)["op"] == "scope.describe"
        })
        .await
        .expect("parent scope.describe");
    assert_eq!(body(&describe)["ref"], "head", "{}", body(&describe));
    let live = subc_protocol::session::ModuleControlResponseToModule::ScopeDescribe {
        status: subc_protocol::scope::ScopeStatus::Live,
        scope_epoch: Some(7),
        scope: Some(flow_head_stamp()),
        daemon_incarnation: "test-daemon".into(),
        owner_synced: true,
        owner_configured: true,
    };
    daemon
        .send(
            FrameType::Response,
            0,
            0,
            describe.header.corr,
            Some(serde_json::to_value(live).unwrap()),
        )
        .await;
    let reply = daemon.reply(2, corr).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{}", body(&reply));
    assert_eq!(
        body(&reply),
        json!({
            "bytes_base64":"YWJj",
            "size":3,
            "sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        })
    );
}

#[tokio::test]
async fn file_read_exact_on_tool_provider_v1_route_without_flow_scope_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    std::fs::write(root.join("project/flow-script.txt"), b"abc").unwrap();
    daemon
        .bind_route(2, 1, "basal", None, false, "head-session", true)
        .await;
    let reply = daemon
        .call(2, json!({"op":"file.read_exact","path":"flow-script.txt"}))
        .await;
    assert_eq!(reply.header.ty, FrameType::Error, "{}", body(&reply));
    assert_eq!(body(&reply)["code"], "file_read_exact_route_not_admitted");
    assert_eq!(body(&reply)["message"], "Route not admitted: owner.");
}

#[tokio::test]
async fn file_read_exact_refusal_leaves_route_ready_for_next_request() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("module");
    let mut daemon = Daemon::spawn(&root, &["scope.describe"]).await;
    daemon
        .bind_route(2, 1, "basal", None, false, "head-session", true)
        .await;
    for _ in 0..2 {
        let reply = daemon
            .call(2, json!({"op":"file.read_exact","path":"absent.txt"}))
            .await;
        assert_eq!(reply.header.ty, FrameType::Error, "{}", body(&reply));
        assert_eq!(body(&reply)["code"], "file_read_exact_route_not_admitted");
        let next = daemon
            .call(2, json!({"name":"late_results","arguments":{}}))
            .await;
        assert_eq!(next.header.ty, FrameType::Response, "{}", body(&next));
    }
}
