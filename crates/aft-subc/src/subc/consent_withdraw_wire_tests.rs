use super::*;
use crate::db::call_ledger::{self, Row, State};
use crate::subc::test_support::test_root;
use serde_json::{json, Value};
use std::sync::{OnceLock, Weak};
use tokio::{io::DuplexStream, sync::watch};

const ROUTE: RouteChannel = RouteChannel {
    channel: 1,
    epoch: 1,
};
const LIMIT: Duration = Duration::from_secs(15);

tokio::task_local! {
    pub(super) static TEST_LEDGER_EDGE: Arc<OnceLock<Weak<tool_provider::LedgerEdge>>>;
}

fn dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "configure" => crate::commands::configure::handle_configure(&request, ctx),
        "bash" => crate::commands::bash::handle(&request, ctx),
        command => panic!("unexpected dispatch: {command}"),
    }
}

pub(super) struct Fixture {
    _project: tempfile::TempDir,
    _storage: tempfile::TempDir,
    pub(super) root: ProjectRootId,
    pub(super) session: String,
    pub(super) metrics: Arc<DispatchPathMetrics>,
    pub(super) executor: Arc<Executor>,
    db: Arc<crate::db::DbMutex>,
    ledger: Arc<OnceLock<Weak<tool_provider::LedgerEdge>>>,
    wire: DuplexStream,
    module: std::thread::JoinHandle<Result<ModuleLoopExit, SubcError>>,
    seen: Vec<Frame>,
}

impl Fixture {
    pub(super) async fn start(session: &str, profile: &str) -> Self {
        // Another test of this process may set a storage folder of its own.
        let _storage = crate::test_env::without_storage_override();
        let session = format!("consent-withdraw-{session}");
        let (project, root) = test_root(&session);
        let storage = tempfile::tempdir().unwrap();
        let settings = storage.path().join("aft.jsonc");
        std::fs::write(
            &settings,
            json!({
                "storage_dir": storage.path(),
                "sandbox": {"profile": {"head":profile}, "escape":"ask"},
                "indexes":{"trigram":false,"semantic":false,"callgraph":false},
                "lsp":{"auto_install":false}, "github":{"shim":false},
            })
            .to_string(),
        )
        .unwrap();
        lower_hooks::register();
        let app = crate::test_app();
        let db = app.open_db(&storage.path().join("aft.db")).unwrap();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let module_metrics = metrics.clone();
        let module_storage = storage.path().to_path_buf();
        let (wire, module_wire) = tokio::io::duplex(128 * 1024);
        let executor = Arc::new(Executor::new());
        let module_executor = executor.clone();
        let ledger = Arc::new(OnceLock::new());
        let module_ledger = ledger.clone();
        let module = task_scope_runtime::spawn_module_loop(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (read, write) = tokio::io::split(module_wire);
            runtime.block_on(TEST_LEDGER_EDGE.scope(
                module_ledger,
                task_scope_runtime::run_module_loop(
                    read,
                    write,
                    &module_storage.join("absent-connection.json"),
                    app,
                    module_executor,
                    dispatch,
                    Some(settings),
                    false,
                    usize::MAX,
                    None,
                    &module_storage,
                    QuiescedLsp::ReapInBackground,
                    Some(module_metrics),
                    None,
                    None,
                ),
            ))
        });
        let mut f = Self {
            _project: project,
            _storage: storage,
            root,
            session,
            metrics,
            executor,
            db,
            ledger,
            wire,
            module,
            seen: vec![],
        };
        let hello = tokio::time::timeout(LIMIT, read_frame(&mut f.wire))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        f.send(
            FrameType::HelloAck,
            0,
            hello.header.corr,
            json!({"negotiated_ver":PROTOCOL_VERSION}),
        )
        .await;
        assert!(f.call(0, 1, json!({
            "op":"route.bind", "route_channel":ROUTE.channel, "epoch":ROUTE.epoch,
            "target":{"kind":"tool_provider","module_id":"aft"},
            "identity":{"harness":"opencode", "session":f.session, "project_root":f.root.as_path()},
            "principal":{"kind":"reserved", "module_id":"broca"},
            "scope":f.stamp(), "call_mode":"classic", "consumer_capabilities":[result_body::RESULT_FORMAT,"held-reply/v1"],
            "role_versions":{"tool-provider":"v1"},
        })).await.is_object());
        f
    }

    fn stamp(&self) -> Value {
        json!({"owner":{"kind":"reserved", "module_id":"prefrontal"}, "kind":"head",
            "ref":self.session, "scope_epoch":1, "owner_authorized":true,
            "attributes":{"agent_id":self.session}})
    }

    async fn send(&mut self, ty: FrameType, channel: u16, corr: u64, body: Value) {
        let bytes = if body.is_null() {
            vec![]
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        let frame = Frame::build(
            ty,
            control_flags(),
            channel,
            u32::from(channel != 0),
            corr,
            bytes,
        )
        .unwrap();
        write_frame(&mut self.wire, &frame).await.unwrap();
    }

    async fn receive(&mut self, channel: u16, corr: u64, ty: FrameType) -> Frame {
        tokio::time::timeout(LIMIT, async {
            loop {
                let frame = read_frame(&mut self.wire).await.unwrap().unwrap();
                if frame.header.channel == channel
                    && frame.header.corr == corr
                    && (frame.header.ty == ty
                        || matches!(frame.header.ty, FrameType::Response | FrameType::Error))
                {
                    assert_eq!(
                        frame.header.ty,
                        ty,
                        "{}",
                        String::from_utf8_lossy(&frame.body)
                    );
                    return frame;
                }
                self.seen.push(frame);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {ty:?} on {channel}/{corr}"))
    }

    async fn call(&mut self, channel: u16, corr: u64, body: Value) -> Value {
        self.send(FrameType::Request, channel, corr, body).await;
        serde_json::from_slice(&self.receive(channel, corr, FrameType::Response).await.body)
            .unwrap()
    }

    pub(super) async fn bash(&mut self, corr: u64, key: &str, args: Value) {
        self.send(
            FrameType::Request,
            ROUTE.channel,
            corr,
            json!({"name":"bash", "preset":"head",
            "arguments": args, "call_key":key}),
        )
        .await;
    }

    pub(super) async fn held(&mut self, corr: u64, key: &str) {
        let reply = self.receive(ROUTE.channel, corr, FrameType::Response).await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["held"]["reason"], "consent", "{body}");
        assert_eq!(self.row(key).state, State::Prepared);
        assert!(self.metrics.held_bash_calls.phase(ROUTE, corr).is_some());
        assert!(self.tracked(corr));
    }

    pub(super) async fn withdraw(&mut self, corr: u64, key: &str) -> Value {
        self.withdraw_for(corr, key, None).await
    }

    async fn withdraw_for(&mut self, corr: u64, key: &str, reason: Option<Value>) -> Value {
        let mut arguments = json!({"call_key":key});
        if let Some(reason) = reason {
            arguments["reason"] = reason;
        }
        self.call(
            ROUTE.channel,
            corr,
            json!({"name":"tool.withdraw", "arguments":arguments}),
        )
        .await
    }

    fn row(&self, key: &str) -> Row {
        let conn = self.db.lock().unwrap();
        let carrier = conn
            .query_row(
                "SELECT carrier FROM call_ledger WHERE call_key=?1",
                [key],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        call_ledger::get(
            &conn,
            &call_ledger::Key {
                carrier,
                call_key: key.into(),
            },
        )
        .unwrap()
        .unwrap()
    }

    async fn wait_released(&self, corr: u64) {
        eventually(|| self.metrics.held_bash_calls.phase(ROUTE, corr).is_none()).await;
        eventually(|| !self.tracked(corr)).await;
    }

    fn tracked(&self, corr: u64) -> bool {
        self.ledger
            .get()
            .unwrap()
            .upgrade()
            .unwrap()
            .tracks_request(ROUTE, corr)
    }

    async fn assert_no_second_reply(&mut self, corr: u64) -> Value {
        let page = self
            .call(
                ROUTE.channel,
                999,
                json!({"name":"late_results", "arguments":{}}),
            )
            .await;
        if let Some(frame) = self.seen.iter().find(|frame| {
            frame.header.channel == ROUTE.channel
                && frame.header.corr == corr
                && matches!(frame.header.ty, FrameType::Response | FrameType::Error)
        }) {
            panic!(
                "second reply for held call {corr}: {}",
                String::from_utf8_lossy(&frame.body)
            );
        }
        page
    }

    pub(super) async fn assert_withdrawn_without_result(&mut self, corr: u64, key: &str) {
        self.wait_released(corr).await;
        let page = self.assert_no_second_reply(corr).await;
        let saved = self.row(key);
        assert_eq!(saved.state, State::Settled);
        assert_eq!(saved.outcome.as_deref(), Some("not_started"));
        let terminal: Value = serde_json::from_slice(&saved.frame.unwrap().body).unwrap();
        assert_eq!(terminal["code"], "not_started", "{terminal}");
        assert!(
            page["entries"].as_array().unwrap().iter().all(|entry| {
                entry["call_key"] != key
                    || (entry["kind"] == "not_started" && entry["reason"] == "withdrawn")
            }),
            "{page}"
        );
    }

    pub(super) async fn stop(mut self) {
        self.send(FrameType::Goodbye, 0, 0, Value::Null).await;
        drop(self.wire);
        self.module.join().unwrap().unwrap();
    }
}

async fn eventually(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(LIMIT, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition did not settle");
}

struct Cards {
    opened: mpsc::UnboundedSender<Value>,
    withdrawn: mpsc::UnboundedSender<Value>,
    answer: watch::Receiver<Option<Value>>,
    panic_withdrawal: Option<Arc<Notify>>,
    recording: Option<Value>,
    capability: bool,
}

impl consent::ConsentTransport for Cards {
    fn supports_person_stopped(&self, _: Duration) -> consent::presence::CapabilityFuture {
        let capability = self.capability;
        Box::pin(async move { capability })
    }

    fn call(&self, call: ConsentCall) -> ConsentFuture {
        match call.method {
            "consent.request" => {
                let id = if call.params["kind"] == "sandbox_escape" {
                    "el_wire"
                } else {
                    "acc_wire"
                };
                self.opened.send(call.params).unwrap();
                let reply = self.recording.as_ref().map_or_else(
                    || json!({"elicitation_id":id}),
                    |case| case["filing"]["reply"]["result"].clone(),
                );
                Box::pin(async move { Ok(reply) })
            }
            "consent.await" => {
                let mut answer = self.answer.clone();
                Box::pin(async move {
                    Ok(answer
                        .wait_for(Option::is_some)
                        .await
                        .unwrap()
                        .clone()
                        .unwrap())
                })
            }
            "consent.withdraw" => {
                let reply = self.recording.as_ref().map_or_else(
                    || json!({}),
                    |case| case["withdraw"]["reply"]["result"].clone(),
                );
                self.withdrawn.send(call.params).unwrap();
                let panic_withdrawal = self.panic_withdrawal.clone();
                Box::pin(async move {
                    if let Some(gate) = panic_withdrawal {
                        gate.notified().await;
                        panic!("card transport panicked during withdrawal");
                    }
                    Ok(reply)
                })
            }
            "consent.report_execution" => Box::pin(async { Ok(json!({})) }),
            method => panic!("unexpected consent operation: {method}"),
        }
    }
}

struct Person {
    _guard: consent::TestTransportGuard,
    opened: mpsc::UnboundedReceiver<Value>,
    withdrawn: mpsc::UnboundedReceiver<Value>,
    answer: watch::Sender<Option<Value>>,
}

impl Person {
    async fn new() -> Self {
        Self::with_panic_on_withdrawal(None).await
    }

    async fn with_panic_on_withdrawal(panic_withdrawal: Option<Arc<Notify>>) -> Self {
        Self::install(panic_withdrawal, None, false).await
    }

    async fn install(
        panic_withdrawal: Option<Arc<Notify>>,
        recording: Option<Value>,
        capability: bool,
    ) -> Self {
        let guard = consent::TestTransportGuard::lock().await;
        let (opened, cards) = mpsc::unbounded_channel();
        let (withdrawn, withdrawals) = mpsc::unbounded_channel();
        let (answer, replies) = watch::channel(None);
        guard.install(Arc::new(Cards {
            opened,
            withdrawn,
            answer: replies,
            panic_withdrawal,
            recording,
            capability,
        }));
        Self {
            _guard: guard,
            opened: cards,
            withdrawn: withdrawals,
            answer,
        }
    }

    async fn card(&mut self) -> Value {
        tokio::time::timeout(LIMIT, self.opened.recv())
            .await
            .expect("permission card was not filed")
            .unwrap()
    }

    fn approve(&self, card: &Value) {
        let record = if card["kind"] == "sandbox_escape" {
            json!({"state":"answered", "kind":"sandbox_escape", "elicitation_id":"el_wire",
                "answered_by":"user", "answered_choice_id":"run_once", "sandbox_escape":card["sandbox_escape"]})
        } else {
            json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"})
        };
        self.answer.send_replace(Some(record));
    }

    async fn withdrawn(&mut self, id: &str) {
        assert_eq!(self.withdrawal().await, json!({"elicitation_id":id}));
    }

    async fn withdrawal(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(2), self.withdrawn.recv())
            .await
            .expect("tool.withdraw did not take the permission card away")
            .unwrap()
    }
}

fn recordings() -> Value {
    serde_json::from_str(include_str!(
        "../../tests/consent/fixtures/consent-person-stopped-v1-pretag/cases.json"
    ))
    .unwrap()
}

fn escape(command: &str) -> Value {
    json!({"command":command, "description":"Run the fixture command",
        "escape_sandbox":"Run the fixture outside the sandbox once.", "wait":true, "timeout":60000})
}

#[tokio::test]
async fn consent_withdraw_held_head_escape_takes_card_away_and_ignores_late_yes() {
    let mut person = Person::new().await;
    let mut f = Fixture::start("escape", "strict").await;
    let command = "touch late-start";
    f.bash(10, "escape", escape(command)).await;
    f.held(10, "escape").await;
    let card = person.card().await;
    assert_eq!(card["sandbox_escape"]["command"], command);
    let withdrawn = f.withdraw(11, "escape").await;
    assert_eq!(withdrawn["answer"], "withdrawn", "{withdrawn}");
    person.withdrawn("el_wire").await;
    // Let even a stale yes escape from the card service. There is no longer
    // a waiter that can act on it.
    person.approve(&card);
    f.assert_withdrawn_without_result(10, "escape").await;
    assert!(!f.root.as_path().join("late-start").exists());
    f.stop().await;
}

#[tokio::test]
async fn consent_withdraw_replays_recorded_sandbox_stop_only_for_capable_approvals() {
    let all = recordings();
    let case = &all["command_outside_the_sandbox"];
    let recorded = &case["withdraw"]["request"]["params"];
    for (name, reason, capable, tagged) in [
        ("person", Some(json!("person_stopped")), true, true),
        ("old-approvals", Some(json!("person_stopped")), false, false),
        ("no-reason", None, true, false),
        ("unknown-reason", Some(json!("future_reason")), true, false),
        ("non-word", Some(json!(42)), true, false),
    ] {
        let mut person = Person::install(None, Some(case.clone()), capable).await;
        let mut f = Fixture::start(name, "strict").await;
        f.bash(10, "escape", escape("touch late-start")).await;
        f.held(10, "escape").await;
        person.card().await;
        assert_eq!(
            f.withdraw_for(11, "escape", reason).await["answer"],
            "withdrawn"
        );
        let expected = if tagged {
            recorded.clone()
        } else {
            json!({"elicitation_id":recorded["elicitation_id"]})
        };
        assert_eq!(person.withdrawal().await, expected, "{name}");
        f.assert_withdrawn_without_result(10, "escape").await;
        assert!(!f.root.as_path().join("late-start").exists());
        f.stop().await;
    }
}

#[tokio::test]
async fn consent_withdraw_held_head_escape_retires_the_call_even_if_card_transport_panics() {
    let gate = Arc::new(Notify::new());
    let mut person = Person::with_panic_on_withdrawal(Some(gate.clone())).await;
    let mut f = Fixture::start("panic", "strict").await;
    f.bash(10, "panic", escape("touch panic-started")).await;
    f.held(10, "panic").await;
    person.card().await;
    let answer = f.withdraw(11, "panic").await;
    assert_eq!(answer["answer"], "withdrawn", "{answer}");
    person.withdrawn("el_wire").await;

    // Keep an observation of the ledger after the panic tears the module down.
    let ledger = f.ledger.get().unwrap().upgrade().unwrap();
    gate.notify_one();
    f.receive(0, 0, FrameType::Goodbye).await;
    assert!(!ledger.tracks_request(ROUTE, 10));
    assert!(f.metrics.held_bash_calls.phase(ROUTE, 10).is_none());
    assert!(!f
        .seen
        .iter()
        .any(|frame| frame.header.channel == ROUTE.channel
            && frame.header.corr == 10
            && matches!(frame.header.ty, FrameType::Response | FrameType::Error)));
    assert_eq!(f.row("panic").outcome.as_deref(), Some("not_started"));
    assert!(!f.root.as_path().join("panic-started").exists());
    let _ = f.module.join().unwrap();
}

#[tokio::test]
async fn consent_withdraw_held_head_file_card_takes_it_away_and_ignores_late_yes() {
    check_file_withdraw(false).await;
}

#[tokio::test]
async fn consent_withdraw_replays_recorded_file_stop_without_closing_another_calls_card() {
    check_file_withdraw(true).await;
}

async fn check_file_withdraw(shared: bool) {
    let all = recordings();
    let case = &all["file_question"];
    let mut person = if shared {
        Person::install(None, Some(case.clone()), true).await
    } else {
        Person::new().await
    };
    let mut f = Fixture::start("file", "off").await;
    f.executor
        .actor_context(&f.root)
        .unwrap()
        .update_config(|config| {
            config.remote_exec.enabled = true;
            config.file_access.outside_project = crate::config::OutsideProject::Ask;
        });
    // A worktree outside the project and system temp needs permission for a
    // file returned by a build-server command. No remote runner is needed:
    // returning the file is checked before submission.
    let parent = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"),
    )
    .join("../../target");
    std::fs::create_dir_all(&parent).unwrap();
    let checkout = tempfile::Builder::new()
        .prefix("consent-return-path-")
        .tempdir_in(parent)
        .unwrap();
    std::fs::create_dir(checkout.path().join(".git")).unwrap();
    let args = json!({"command":"printf ran > result.txt", "description":"Return a fixture file",
        "workdir":checkout.path(), "runon":"linux", "return_paths":["result.txt"], "wait":true});
    f.bash(10, "file", args.clone()).await;
    f.held(10, "file").await;
    let card = person.card().await;
    assert_eq!(card["operation"], "write", "{card}");
    if shared {
        f.bash(12, "other-file", args).await;
        f.held(12, "other-file").await;
        let other = person.card().await;
        assert_eq!(other["call_key"], card["call_key"]);
        let reason = Some(json!("person_stopped"));
        assert_eq!(
            f.withdraw_for(11, "file", reason.clone()).await["answer"],
            "withdrawn"
        );
        f.assert_withdrawn_without_result(10, "file").await;
        assert!(matches!(
            person.withdrawn.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(f.row("other-file").state, State::Prepared);
        assert_eq!(
            f.withdraw_for(13, "other-file", reason).await["answer"],
            "withdrawn"
        );
        assert_eq!(
            person.withdrawal().await,
            case["withdraw"]["request"]["params"]
        );
        f.assert_withdrawn_without_result(12, "other-file").await;
    } else {
        let answer = f.withdraw(11, "file").await;
        assert_eq!(answer["answer"], "withdrawn", "{answer}");
        person.withdrawn("acc_wire").await;
    }
    person.approve(&card);
    f.assert_withdrawn_without_result(10, "file").await;
    assert!(!checkout.path().join("result.txt").exists());
    f.stop().await;
}

#[cfg(target_os = "linux")]
async fn started(f: &Fixture) -> u32 {
    let path = f.root.as_path().join("running-pid");
    let mut pid = None;
    eventually(|| {
        pid = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        pid.is_some()
    })
    .await;
    pid.unwrap()
}

#[cfg(target_os = "linux")]
fn alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(target_os = "linux")]
const RUNNING: &str = "echo $$ > running-pid; exec sleep 60";

#[cfg(target_os = "linux")]
#[tokio::test]
async fn consent_yes_racing_withdraw_never_leaves_a_command_running() {
    let mut person = Person::new().await;
    let mut f = Fixture::start("race", "strict").await;
    f.bash(10, "race", escape(RUNNING)).await;
    f.held(10, "race").await;
    let card = person.card().await;
    person.approve(&card);
    let answer = f.withdraw(11, "race").await;
    let pid_path = f.root.as_path().join("running-pid");
    f.wait_released(10).await;
    match answer["answer"].as_str() {
        Some("withdrawn") => assert!(!pid_path.exists(), "a withdrawn call started"),
        Some("already_started") => {
            if let Ok(pid) = std::fs::read_to_string(pid_path) {
                assert!(
                    !alive(pid.trim().parse().unwrap()),
                    "started task {pid} survived withdrawal"
                );
            }
        }
        _ => panic!("unexpected withdrawal answer: {answer}"),
    }
    f.assert_no_second_reply(10).await;
    f.stop().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn consent_approved_held_head_escape_links_running_task_and_withdraw_stops_it() {
    let mut person = Person::new().await;
    let mut f = Fixture::start("running", "strict").await;
    f.bash(10, "running", escape(RUNNING)).await;
    f.held(10, "running").await;
    let card = person.card().await;
    person.approve(&card);
    let pid = started(&f).await;
    let row = f.row("running");
    assert_eq!(
        row.state,
        State::DispatchStarted,
        "running process {pid}: {row:?}"
    );
    eventually(|| f.row("running").task_id.is_some()).await;
    assert!(alive(pid), "the task must still be running when withdrawn");
    let answer = f.withdraw(11, "running").await;
    assert_eq!(answer["answer"], "already_started", "{answer}");
    eventually(|| !alive(pid)).await;
    f.wait_released(10).await;
    f.assert_no_second_reply(10).await;
    f.stop().await;
}
