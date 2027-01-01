use super::*;
use subc_protocol::{scope::ScopeStatus, session::ModuleControlResponseToModule};

struct CardRequest {
    operation: String,
    answer: oneshot::Sender<Value>,
}

struct Cards {
    opened: mpsc::UnboundedSender<CardRequest>,
    answers: StdMutex<HashMap<String, oneshot::Receiver<Value>>>,
    count: AtomicU64,
}

impl consent::ConsentTransport for Cards {
    fn call(&self, call: consent::ConsentCall) -> consent::ConsentFuture {
        match call.method {
            "consent.request" => {
                let (answer, receive) = oneshot::channel();
                let id = format!("acc_{}", self.count.fetch_add(1, Ordering::Relaxed));
                self.answers.lock().unwrap().insert(id.clone(), receive);
                self.opened
                    .send(CardRequest {
                        operation: call.params["operation"].as_str().unwrap().into(),
                        answer,
                    })
                    .unwrap();
                Box::pin(async move { Ok(json!({"elicitation_id":id})) })
            }
            "consent.await" => {
                let id = call.params["elicitation_id"].as_str().unwrap();
                let answer = self.answers.lock().unwrap().remove(id).unwrap();
                Box::pin(async move { Ok(answer.await.unwrap()) })
            }
            "consent.withdraw" => Box::pin(async { Ok(json!({})) }),
            _ => panic!("unexpected consent operation: {}", call.method),
        }
    }
}

pub(in crate::subc) struct Peer {
    daemon: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    incoming: mpsc::Receiver<Frame>,
    reader: tokio::task::JoinHandle<()>,
    ended: HashSet<String>,
    probes: HashSet<String>,
    unsynced_once: HashSet<String>,
    waiting: Vec<Frame>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Peer {
    pub(in crate::subc) async fn start(mut daemon: tokio::io::DuplexStream) -> Self {
        hello(
            &mut daemon,
            vec![subc_protocol::scope::SCOPE_DESCRIBE_OP.into()],
        )
        .await;
        Self::after_hello(daemon)
    }

    pub(in crate::subc) async fn start_with_local_settings(
        mut daemon: tokio::io::DuplexStream,
    ) -> Self {
        let hello = read_frame(&mut daemon).await.unwrap().unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        // A managed settings peer supplies its own user tier instead of the
        // local file that the settings fixture changes between tool calls.
        write_frame(
            &mut daemon,
            &Frame::build(
                FrameType::HelloAck,
                control_flags(),
                0,
                0,
                hello.header.corr,
                b"{}".to_vec(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        Self::after_hello(daemon)
    }

    fn after_hello(daemon: tokio::io::DuplexStream) -> Self {
        let (mut reader, daemon) = tokio::io::split(daemon);
        let (send, incoming) = mpsc::channel(64);
        let reader = tokio::spawn(async move {
            while let Some(frame) = read_frame(&mut reader).await.unwrap() {
                if send.send(frame).await.is_err() {
                    break;
                }
            }
        });
        Self {
            daemon,
            incoming,
            reader,
            ended: HashSet::new(),
            probes: HashSet::new(),
            unsynced_once: HashSet::new(),
            waiting: vec![],
        }
    }

    // Service control replies while waiting for an out-of-band event such as
    // a consent card or shell start. Receive whole frames via the reader task
    // so selecting the event cannot abandon a partially decoded frame.
    async fn pump_until<T>(&mut self, event: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(event);
        loop {
            tokio::select! {
                done = &mut event => return done,
                frame = self.incoming.recv() => {
                    let frame = frame.expect("daemon stream closed before the awaited event");
                    if !self.describe(&frame).await {
                        self.waiting.push(frame);
                    }
                }
            }
        }
    }

    pub(super) async fn signal(&mut self, ty: FrameType, channel: u16, corr: u64) {
        let epoch = u32::from(channel != 0);
        let frame = Frame::build(ty, control_flags(), channel, epoch, corr, vec![]).unwrap();
        write_frame(&mut self.daemon, &frame).await.unwrap();
    }

    async fn send(&mut self, channel: u16, corr: u64, body: Value) {
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            channel,
            u32::from(channel != 0),
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        write_frame(&mut self.daemon, &frame).await.unwrap();
    }

    async fn describe(&mut self, frame: &Frame) -> bool {
        if frame.header.ty != FrameType::Request || frame.header.channel != 0 {
            return false;
        }
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        if body["op"] != "scope.describe" {
            return false;
        }
        let scope_ref = body["ref"].as_str().unwrap();
        self.probes.insert(scope_ref.into());
        let ended = self.ended.contains(scope_ref);
        let live = !ended && !self.unsynced_once.remove(scope_ref);
        let answer = ModuleControlResponseToModule::ScopeDescribe {
            status: if live {
                ScopeStatus::Live
            } else {
                ScopeStatus::NotLive
            },
            scope_epoch: live.then_some(1),
            daemon_incarnation: "remote-wire".into(),
            owner_synced: ended,
            owner_configured: true,
            scope: None,
        };
        write_frame(
            &mut self.daemon,
            &Frame::build(
                FrameType::Response,
                control_flags(),
                0,
                0,
                frame.header.corr,
                serde_json::to_vec(&answer).unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        true
    }

    async fn receive(&mut self, channel: u16, corr: u64) -> Frame {
        let matches = |frame: &Frame| {
            frame.header.channel == channel
                && frame.header.corr == corr
                && frame.header.ty != FrameType::Request
        };
        if let Some(index) = self.waiting.iter().position(matches) {
            return self.waiting.remove(index);
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let frame = self.incoming.recv().await.unwrap();
                if matches(&frame) {
                    return frame;
                }
                if !self.describe(&frame).await {
                    self.waiting.push(frame);
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no reply on channel {channel} for correlation {corr}"))
    }

    pub(in crate::subc) async fn call(&mut self, channel: u16, corr: u64, body: Value) -> Frame {
        self.send(channel, corr, body).await;
        self.receive(channel, corr).await
    }

    pub(super) fn describe_unsynced_once(&mut self, scope_ref: &str) {
        self.unsynced_once.insert(scope_ref.into());
    }

    pub(super) async fn saw_probe(&mut self, scope_ref: &str) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while !self.probes.contains(scope_ref) {
                let frame = self.incoming.recv().await.unwrap();
                if !self.describe(&frame).await {
                    self.waiting.push(frame);
                }
            }
        })
        .await
        .expect("scope was not enrolled");
    }
}

fn tool(name: &str, args: Value, corr: u64) -> Value {
    let schema_pin = if name == "apply_patch" {
        "tp1:apply_patch:fa62c9797e5d14436714f5630d15815d2adc1185023a3dcba3f3ed20fc9f0548:1".into()
    } else {
        pin(name, CatalogPreset::Head, false, false, None)
    };
    request(name, "head", args, &format!("key-{corr}"), schema_pin)
}

fn worker_bind(channel: u16, pairing: &str, scope_ref: &str) -> Value {
    let mut bind = remote_bind(channel, pairing, &[HELD, RESULT, YIELD]);
    bind["scope"]["ref"] = json!(scope_ref);
    bind["scope"]["attributes"]["federated"]["remote_claim"] = json!({
        "kind":"worker", "worker_ref":"c".repeat(64), "owner_module_id":"worker-owner", "on_behalf_of":"remote-agent"
    });
    bind
}

fn edit_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "configure" => crate::commands::configure::handle_configure(&request, ctx),
        "read" => crate::commands::read::handle_read(&request, ctx),
        "write" => crate::commands::write::handle_write(&request, ctx),
        "edit_match" => crate::commands::edit_match::handle_edit_match(&request, ctx),
        "batch" => crate::commands::batch::handle_batch(&request, ctx),
        "apply_patch" => crate::commands::apply_patch::handle_apply_patch(&request, ctx),
        "move_file" => crate::commands::move_file::handle_move_file(&request, ctx),
        "delete_file" => crate::commands::delete_file::handle_delete_file(&request, ctx),
        _ => panic!("unexpected dispatch: {}", request.command),
    }
}

async fn card(
    cards: &mut mpsc::UnboundedReceiver<CardRequest>,
    operation: &str,
) -> oneshot::Sender<Value> {
    let card = tokio::time::timeout(Duration::from_secs(15), cards.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(card.operation, operation);
    card.answer
}

fn allow(answer: oneshot::Sender<Value>) {
    answer
        .send(json!({"state":"settled", "answered_by":"user", "outcome":"allow_scope"}))
        .unwrap();
}

async fn cancel_and_revoke_queued_edits(
    peer: &mut Peer,
    executor: &Executor,
    root: &ProjectRootId,
    grant: &str,
) {
    let mut operator = bind(91, "cingulate", Value::Null, "management_surface");
    operator["principal"] = json!({"kind":"reserved", "module_id":"cingulate"});
    reply(peer.call(0, 740, operator).await);

    let (entered, wait_for_entry) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let barrier = executor.submit_async(
        root.clone(),
        Lane::Mutating,
        "test holds mutating lane".into(),
        Box::new(move |_| {
            entered.send(()).unwrap();
            blocked
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_default();
            Response::success("barrier", json!({}))
        }),
    );
    wait_for_entry.await.unwrap();
    for (corr, path) in [(741, "cancelled.txt"), (742, "revoked.txt")] {
        peer.send(
            3,
            corr,
            tool(
                "write",
                json!({"path":path,"content":"must not write"}),
                corr,
            ),
        )
        .await;
        let id = format!("remote-file-3-{corr}");
        tokio::time::timeout(Duration::from_secs(15), async {
            while executor.queued_lane_for_test(root, &id) != Some(Lane::Mutating) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("authorized file call entered the queue");
    }
    peer.signal(FrameType::Cancel, 3, 741).await;
    let error = refusal(peer.receive(3, 741).await, "cancelled");
    assert_eq!(error.message, "request cancelled");
    assert_eq!(
        executor.queued_lane_for_test(root, "remote-file-3-741"),
        None
    );
    let revoked = reply(
        peer.call(
            91,
            743,
            json!({"method":"permissions.revoke", "params":{"id":grant}}),
        )
        .await,
    );
    assert_eq!(revoked["result"]["outcome"], "revoked");
    release.send(()).unwrap();
    barrier.await.unwrap();
    refusal(peer.receive(3, 742).await, "remote_access_denied");
    for path in ["cancelled.txt", "revoked.txt"] {
        assert!(
            !root.as_path().join(path).exists(),
            "queued write landed: {path}"
        );
    }
    assert!(!peer
        .waiting
        .iter()
        .any(|f| f.header.channel == 3 && f.header.corr == 741));
}

#[cfg(unix)]
async fn refuses_checkout_control_edits(peer: &mut Peer, root: &Path) {
    let git = |args: &[&str]| {
        let output = crate::git_test_support::git_command()
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-q"]);
    git(&["config", "--local", "core.hooksPath", "tools/git-hooks"]);
    for dir in [".cortexkit/aft/filters", "tools/git-hooks"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let config = std::fs::read(root.join(".git/config")).unwrap();
    for path in [
        ".cortexkit/aft.jsonc",
        ".cortexkit/aft/filters/custom",
        "tools/git-hooks/config",
    ] {
        std::fs::write(root.join(path), "original\n").unwrap();
    }
    std::os::unix::fs::symlink(".git", root.join("git-alias")).unwrap();
    std::os::unix::fs::symlink(".cortexkit/aft.jsonc", root.join("aft-alias")).unwrap();
    // Control files with a fixed name are refused by that name. A second check
    // finds those that only this checkout's Git settings or links lead to.
    let (named, found) = ("access_project_control", "denied_floor");
    let paths = [
        (".git/config", named),
        (".git/hooks/pre-commit", named),
        (".cortexkit/aft.jsonc", named),
        (".cortexkit/aft/filters/custom", named),
        (".vscode/tasks.json", named),
        (".envrc", named),
        ("git-alias/config", named),
        ("tools/git-hooks/config", found),
        ("aft-alias", found),
    ];
    let mut corr = 1500;
    for (path, code) in paths {
        for (name, args) in [
            ("write", json!({"path":path,"content":"changed"})),
            (
                "edit",
                json!({"path":path,"edits":[{"oldString":"original","newString":"changed"}]}),
            ),
            (
                "apply_patch",
                json!({"patchText":format!("*** Begin Patch\n*** Add File: {path}\n+changed\n*** End Patch")}),
            ),
        ] {
            refusal(peer.call(3, corr, tool(name, args, corr)).await, code);
            corr += 1;
        }
    }
    assert_eq!(std::fs::read(root.join(".git/config")).unwrap(), config);
    for path in [".git/hooks/pre-commit", ".vscode/tasks.json", ".envrc"] {
        assert!(!root.join(path).exists(), "{path}");
    }
    assert_eq!(
        std::fs::read_to_string(root.join(".cortexkit/aft.jsonc")).unwrap(),
        "original\n"
    );
}

#[cfg(unix)]
async fn refuses_hard_link_alias_edits(peer: &mut Peer, root: &Path) {
    let config = root.join(".git/config");
    let alias = root.join("config-alias.txt");
    let original = std::fs::read(&config).unwrap();
    std::fs::hard_link(&config, &alias).unwrap();
    // The checkout scan must also refuse an otherwise safe target while a
    // protected inode has an alias, even if the edit never names that alias.
    let ordinary = root.join("ordinary-hardlink.txt");
    std::fs::write(&ordinary, "original\n").unwrap();
    refusal(
        peer.call(
            3,
            1599,
            tool(
                "write",
                json!({"path":"ordinary-hardlink.txt","content":"changed\n"}),
                1599,
            ),
        )
        .await,
        "remote_call_not_admitted",
    );
    assert_eq!(std::fs::read(&ordinary).unwrap(), b"original\n");
    for (corr, name, args) in [
        (
            1600,
            "write",
            json!({"path":"config-alias.txt","content":"changed"}),
        ),
        (1601, "delete", json!({"files":["config-alias.txt"]})),
        (
            1602,
            "move",
            json!({"path":"config-alias.txt","destination":"moved.txt"}),
        ),
    ] {
        let frame = peer.call(3, corr, tool(name, args, corr)).await;
        assert_eq!(frame.header.ty, FrameType::Error, "{name}: {frame:?}");
        let error: ErrorBody = serde_json::from_slice(&frame.body).unwrap();
        assert!(
            matches!(
                error.code.as_str(),
                "path_outside_root" | "remote_call_not_admitted" | "denied_floor"
            ),
            "{name}: {error:?}"
        );
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert_eq!(std::fs::read(&alias).unwrap(), original);
        assert!(!root.join("moved.txt").exists());
    }
    std::fs::remove_file(alias).unwrap();

    let other = root.join("ordinary-other.txt");
    std::fs::hard_link(&ordinary, &other).unwrap();
    for (corr, name, args) in [
        (
            1603,
            "write",
            json!({"path":"ordinary-hardlink.txt","content":"changed\n"}),
        ),
        (
            1604,
            "edit",
            json!({"path":"ordinary-hardlink.txt","edits":[{"oldString":"original","newString":"changed"}]}),
        ),
        (
            1605,
            "apply_patch",
            json!({"patchText":"*** Begin Patch\n*** Update File: ordinary-hardlink.txt\n@@\n-original\n+changed\n*** End Patch"}),
        ),
    ] {
        let frame = peer.call(3, corr, tool(name, args, corr)).await;
        assert_eq!(frame.header.ty, FrameType::Error, "{name}: {frame:?}");
        let error: ErrorBody = serde_json::from_slice(&frame.body).unwrap();
        // The temporary-directory floor may reject before the remote guard.
        assert!(
            matches!(error.code.as_str(), "path_outside_root" | "denied_floor"),
            "{name}: {error:?}"
        );
        assert_eq!(std::fs::read(&ordinary).unwrap(), b"original\n");
        assert_eq!(std::fs::read(&other).unwrap(), b"original\n");
    }
    std::fs::remove_file(other).unwrap();
    reply(
        peer.call(
            3,
            1606,
            tool(
                "write",
                json!({"path":"ordinary-hardlink.txt","content":"allowed\n"}),
                1606,
            ),
        )
        .await,
    );
    assert_eq!(std::fs::read(ordinary).unwrap(), b"allowed\n");
}

#[test]
fn every_remote_edit_spelling_requires_read_write() {
    for (name, canonical) in [
        ("write", "write"),
        ("edit", "edit"),
        ("patch", "apply_patch"),
        ("delete", "aft_delete"),
        ("move", "aft_move"),
        ("ast_replace", "ast_grep_replace"),
    ] {
        for spelling in [name, canonical] {
            assert_eq!(dispatch::operation(spelling), Some((name, Mode::ReadWrite)));
        }
    }
}

#[cfg(unix)]
async fn exercise_external_tools(
    peer: &mut Peer,
    cards: &mut mpsc::UnboundedReceiver<CardRequest>,
    ctx: &AppContext,
    root: &Path,
) {
    use crate::sandbox_spawn::ToolLaunchPolicy;

    let path = root.join("fixture.ts");
    let bin = root.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(&path, "export const value = 0;\n").unwrap();
    std::fs::write(root.join("tsconfig.json"), "{}").unwrap();
    let formatter = root.join("formatter-ran");
    let checker = root.join("checker-ran");
    for (program, marker) in [("prettier", &formatter), ("tsc", &checker)] {
        // A marker records a launch without running a real compiler or formatter.
        // The formatter prints its input without the blank lines AFT adds.
        let print = if program == "prettier" {
            "sed '/^$/d'\n"
        } else {
            ""
        };
        let script = format!(
            "#!/bin/sh\nprintf 'launched' > '{}'\n{print}",
            marker.display()
        );
        crate::executable_cache::write_executable(&bin.join(program), script.as_bytes()).unwrap();
    }
    ctx.update_config(|config| {
        config.format_on_edit = true;
        config.validate_on_edit = Some("full".into());
        config
            .formatter
            .insert("typescript".into(), "prettier".into());
        config.checker.insert("typescript".into(), "tsc".into());
    });
    let args =
        json!({"path":"fixture.ts", "edits":[{"oldString":"value = 0", "newString":"value = 1"}]});
    peer.send(4, 725, tool("edit", args, 725)).await;
    allow(peer.pump_until(card(cards, "write")).await);
    let answer = reply(peer.receive(4, 725).await);
    assert_eq!(
        answer["is_error"].as_bool().unwrap_or(false),
        false,
        "{answer}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "export const value = 1;\n"
    );
    assert!(
        !formatter.exists() && !checker.exists(),
        "remote edits must not start formatters or checkers"
    );

    let local = RawRequest {
        id: "local-edit".into(),
        command: "edit_match".into(),
        lsp_hints: None,
        session_id: None,
        params: json!({
            "file": path, "match":"value = 1", "replacement":"value = 2", "validate":"full"
        }),
    };
    let local = ToolLaunchPolicy::with_current(
        Some(ToolLaunchPolicy::unconfined_for_test().shared()),
        || edit_dispatch(local, ctx),
    );
    assert!(local.success, "{local:?}");
    assert_eq!(local.data["formatted"], true);
    assert!(
        formatter.exists() && checker.exists(),
        "the same project must discover and run both local tools"
    );
}

#[tokio::test]
async fn remote_edit_and_scope_end_enforce_attributed_authority() {
    let transport_guard = consent::TestTransportGuard::lock().await;
    let _env = crate::test_env::process_env_lock();
    let (opened, mut cards) = mpsc::unbounded_channel();
    let transport = Arc::new(Cards {
        opened,
        answers: StdMutex::default(),
        count: AtomicU64::new(0),
    });
    transport_guard.install(transport.clone());
    let storage = tempfile::tempdir().unwrap();
    let (_project, root) = test_root("remote-edit-on-b");
    let original = root.as_path().join("in.txt");
    std::fs::write(&original, "original\n").unwrap();
    let outside = storage.path().join("out.txt");
    std::fs::write(&outside, "outside\n").unwrap();
    let app = crate::test_app();
    let db = app.open_db(&storage.path().join("aft.db")).unwrap();
    let key = |pairing: &str| grants::Key {
        pairing_id: pairing.into(),
        caller_id: "remote-agent".into(),
        project_id: "B-project".into(),
        root_kind: "label",
        root_key: "B-root".into(),
    };
    let folder = root.as_path().to_str().unwrap();
    grants::save(
        &db.lock().unwrap(),
        &key("pairing-saved"),
        folder,
        Mode::Read,
        "Remote on B",
        "acc_seed",
    )
    .unwrap();
    let entries = registry(root.as_path());
    let executor = Arc::new(Executor::new());
    let (daemon, stream) = tokio::io::duplex(1024 * 1024);
    let (read, write) = tokio::io::split(stream);
    let connection = storage.path().join("connection.json");
    let module = scope_describe::remote::TEST_POLL_INTERVAL.scope(
        Duration::from_millis(10),
        TEST_REGISTRY.scope(
            Arc::new(move || entries.clone()),
            run_module_loop(
                read,
                write,
                &connection,
                app,
                executor.clone(),
                edit_dispatch,
                Some(bind_config_without_indexes(storage.path())),
                false,
                usize::MAX,
                None,
                storage.path(),
                QuiescedLsp::ReapInBackground,
                None,
                None,
                None,
            ),
        ),
    );
    let exercise = async {
        let mut peer = Peer::start(daemon).await;
        reply(
            peer.call(0, 700, local_runner_bind(90, root.as_path()))
                .await,
        );
        reply(
            peer.call(0, 701, worker_bind(1, "pairing-A", "remote-session"))
                .await,
        );
        reply(
            peer.call(0, 702, worker_bind(2, "pairing-saved", "remote-session"))
                .await,
        );
        reply(
            peer.call(
                0,
                703,
                remote_bind(3, "pairing-saved", &[HELD, RESULT, YIELD]),
            )
            .await,
        );
        let mut run = remote_bind(4, "pairing-run", &[HELD, RESULT, YIELD]);
        run["scope"]["ref"] = json!("run-session");
        run["scope"]["attributes"]["federated"]["remote_claim"] =
            json!({"kind":"run", "agent_id":"remote-agent", "run_id":"run-remote"});
        reply(peer.call(0, 704, run).await);
        reply(
            peer.call(0, 705, remote_bind(5, "pairing-A", &[HELD, RESULT, YIELD]))
                .await,
        );
        for (corr, args, code, message) in [
            (
                780,
                json!({"command":"exit 9", "background":true}),
                "invalid_request",
                "Remote shells can't run in the background.",
            ),
            (
                781,
                json!({"command":"exit 9", "pty":true}),
                "invalid_request",
                "'pty' isn't available for shells on another computer.",
            ),
        ] {
            let error = refusal(peer.call(4, corr, tool("bash", args, corr)).await, code);
            assert_eq!(error.message, message);
        }
        // A sandboxed sender may hold the Bash pin that includes escape. Its
        // call must clear schema validation and be refused by federation.
        let escape_pin = tool_provider::versions::current_pin_tools()
            .find(|tool| {
                tool.name == "bash"
                    && tool.input_schema["properties"]
                        .get("escape_sandbox")
                        .is_some()
                    && tool.input_schema["properties"].get("runon").is_none()
            })
            .expect("a sandboxed Bash catalog schema")
            .schema_pin()
            .encode()
            .unwrap();
        let escape = request(
            "bash",
            "head",
            json!({"command":"exit 9", "escape_sandbox":"read a fixture"}),
            "forbidden-escape",
            escape_pin,
        );
        let error = refusal(peer.call(4, 782, escape).await, "remote_tool_not_available");
        assert_eq!(
            error.message,
            "'escape_sandbox' isn't available for shells on another computer."
        );
        let runon = request(
            "bash",
            "head",
            json!({"command":"exit 9", "runon":"linux"}),
            "forbidden-runon",
            pin("bash", CatalogPreset::Head, true, false, None),
        );
        let error = refusal(peer.call(4, 783, runon).await, "remote_tool_not_available");
        assert_eq!(
            error.message,
            "'runon' isn't available for shells on another computer."
        );
        #[cfg(target_os = "linux")]
        {
            std::os::unix::fs::symlink(storage.path(), root.as_path().join("outside-link"))
                .unwrap();
            refusal(
                peer.call(
                    4,
                    784,
                    tool(
                        "bash",
                        json!({"command":"exit 9", "workdir":"outside-link"}),
                        784,
                    ),
                )
                .await,
                "path_outside_root",
            );
        }
        #[cfg(any(target_os = "macos", windows))]
        {
            let marker = root.as_path().join("must-not-run");
            let args = json!({"command":"touch must-not-run", "background":false, "pty":false});
            let error = refusal(
                peer.call(4, 784, tool("bash", args, 784)).await,
                "sandbox_unavailable",
            );
            assert_eq!(error.message, remote_bash::unavailable().message);
            assert!(!marker.exists());
        }
        assert!(cards.try_recv().is_err(), "a refusal opened a consent card");
        let read = |corr| tool("read", json!({"path":"in.txt"}), corr);
        let edit = |corr| {
            tool(
                "edit",
                json!({"path":"in.txt", "edits":[{"oldString":"original", "newString":"changed"}]}),
                corr,
            )
        };
        let unavailable = refusal(
            peer.call(2, 710, read(710)).await,
            "remote_call_not_admitted",
        );
        assert_eq!(unavailable.message, admission_refusal().message);
        refusal(
            peer.call(3, 711, edit(711)).await,
            "remote_call_not_admitted",
        );
        assert_eq!(transport.count.load(Ordering::Relaxed), 0);
        assert!(text(&reply(peer.call(3, 712, read(712)).await)).contains("original"));

        let ctx = executor.actor_context(&root).unwrap();
        ctx.update_config(|config| config.disabled_tools.clear());
        for (corr, name, args) in [
            (
                713,
                "move",
                json!({"path":outside,"destination":"moved.txt"}),
            ),
            (714, "move", json!({"path":"in.txt","destination":outside})),
            (
                715,
                "apply_patch",
                json!({"patchText":format!("*** Begin Patch\n*** Add File: inside.txt\n+inside\n*** Update File: {}\n@@\n-outside\n+changed\n*** End Patch", outside.display())}),
            ),
            (
                716,
                "apply_patch",
                json!({"patchText":format!("*** Begin Patch\n*** Update File: in.txt\n*** Move to: {}\n@@\n-original\n+changed\n*** End Patch", outside.display())}),
            ),
        ] {
            let frame = peer.call(1, corr, tool(name, args, corr)).await;
            assert_eq!(
                frame.header.ty,
                FrameType::Error,
                "{name} escaped preflight"
            );
            let error: ErrorBody = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(error.code, "path_outside_root", "{name}: {error:?}");
        }
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");
        assert!(!root.as_path().join("inside.txt").exists());
        #[cfg(unix)]
        {
            let absent_outside = storage.path().join("must-not-create.txt");
            std::os::unix::fs::symlink(&absent_outside, root.as_path().join("dangling.txt"))
                .unwrap();
            refusal(
                peer.call(
                    1,
                    719,
                    tool(
                        "write",
                        json!({"path":"dangling.txt", "content":"escaped"}),
                        719,
                    ),
                )
                .await,
                "path_outside_root",
            );
            assert!(!absent_outside.exists());
        }
        ctx.update_config(|config| config.disabled_tools.push("edit".into()));
        refusal(
            peer.call(1, 717, edit(717)).await,
            "remote_tool_not_available",
        );
        assert_eq!(transport.count.load(Ordering::Relaxed), 0);
        ctx.update_config(|config| config.disabled_tools.clear());

        peer.probes.remove("remote-session");
        peer.send(1, 720, read(720)).await;
        peer.saw_probe("remote-session").await;
        allow(card(&mut cards, "read").await);
        assert!(text(&reply(peer.receive(1, 720).await)).contains("original"));
        peer.probes.remove("remote-session");
        peer.describe_unsynced_once("remote-session");
        peer.saw_probe("remote-session").await;
        assert!(text(&reply(peer.call(1, 721, read(721)).await)).contains("original"));
        assert_eq!(
            transport.count.load(Ordering::Relaxed),
            1,
            "unsynced NotLive must retain worker approval"
        );

        peer.send(1, 722, edit(722)).await;
        let late = peer.pump_until(card(&mut cards, "write")).await;
        peer.send(5, 726, read(726)).await;
        let late_save = peer.pump_until(card(&mut cards, "read")).await;
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "original\n");
        peer.ended.insert("remote-session".into());
        refusal(peer.receive(1, 722).await, "remote_access_denied");
        let _ =
            late.send(json!({"state":"settled", "answered_by":"user", "outcome":"allow_scope"}));
        refusal(peer.receive(5, 726).await, "remote_access_denied");
        let _ = late_save
            .send(json!({"state":"settled", "answered_by":"user", "outcome":"allow_scope"}));
        refusal(peer.call(1, 723, read(723)).await, "remote_access_denied");
        assert!(text(&reply(peer.call(3, 724, read(724)).await)).contains("original"));
        assert_eq!(transport.count.load(Ordering::Relaxed), 3);
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "original\n");
        assert!(
            grants::find(&db.lock().unwrap(), &key("pairing-A"), folder, Mode::Read)
                .unwrap()
                .is_none()
        );
        let collision_refusals: u32 = db.lock().unwrap().query_row(
            "SELECT count(*) FROM remote_tool_audit WHERE pairing_id='pairing-saved' AND decision='refused' AND outcome='remote_call_not_admitted'", [], |row| row.get(0),
        ).unwrap();
        assert_eq!(collision_refusals, 2);
        let saved_edit = grants::save(
            &db.lock().unwrap(),
            &key("pairing-saved"),
            folder,
            Mode::ReadWrite,
            "Remote on B",
            "acc_seed",
        )
        .unwrap();
        ctx.update_config(|config| config.disabled_tools.push("edit".into()));
        refusal(
            peer.call(3, 727, edit(727)).await,
            "remote_tool_not_available",
        );
        assert_eq!(transport.count.load(Ordering::Relaxed), 3);
        ctx.update_config(|config| config.disabled_tools.clear());
        let hashline = request(
            "edit",
            "head",
            json!({"patch":"@@ in.txt\n-1:99|original\n+changed"}),
            "hashline-edit",
            tool_provider::remote_pins::hashline_edit_pin(),
        );
        refusal(
            peer.call(3, 729, hashline).await,
            "remote_tool_not_available",
        );
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "original\n");
        reply(peer.call(3, 728, tool("apply_patch", json!({"patchText":"*** Begin Patch\n*** Add File: inside.txt\n+inside\n*** End Patch"}), 728)).await);
        assert_eq!(
            std::fs::read_to_string(root.as_path().join("inside.txt")).unwrap(),
            "inside\n"
        );
        reply(peer.call(3, 731, tool("patch", json!({"patchText":"*** Begin Patch\n*** Add File: canonical.txt\n+canonical\n*** End Patch"}), 731)).await);
        assert_eq!(
            std::fs::read_to_string(root.as_path().join("canonical.txt")).unwrap(),
            "canonical\n"
        );
        let dispatched_patch_calls: u32 = db.lock().unwrap().query_row(
            "SELECT count(*) FROM remote_tool_audit WHERE pairing_id='pairing-saved' AND tool='patch' AND mode='read_write' AND decision='saved_grant'", [], |row| row.get(0),
        ).unwrap();
        assert_eq!(
            dispatched_patch_calls, 2,
            "both wire names must audit as patch"
        );
        reply(
            peer.call(
                3,
                730,
                tool(
                    "move",
                    json!({"path":"inside.txt", "destination":"new-dir/moved.txt"}),
                    730,
                ),
            )
            .await,
        );
        assert!(!root.as_path().join("inside.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.as_path().join("new-dir/moved.txt")).unwrap(),
            "inside\n"
        );
        #[cfg(unix)]
        {
            exercise_external_tools(&mut peer, &mut cards, &ctx, root.as_path()).await;
            refuses_checkout_control_edits(&mut peer, root.as_path()).await;
            refuses_hard_link_alias_edits(&mut peer, root.as_path()).await;
        }
        cancel_and_revoke_queued_edits(&mut peer, &executor, &root, &saved_edit).await;
        write_frame(
            &mut peer.daemon,
            &Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 799, vec![]).unwrap(),
        )
        .await
        .unwrap();
    };
    let (end, ()) = tokio::join!(module, exercise);
    end.unwrap();
}

#[cfg(target_os = "linux")]
#[path = "remote_shell_wire_tests.rs"]
mod shell;

#[cfg(test)]
#[cfg(not(windows))]
use aft_engine::test_bridge::bash_remote::ToolLaunchPolicyTestExt as _;
