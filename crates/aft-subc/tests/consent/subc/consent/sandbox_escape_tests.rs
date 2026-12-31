use super::*;
#[cfg(unix)]
use aft_base::config::SandboxEscape;
#[cfg(any(unix, windows))]
use aft_base::config::SandboxMode;
use aft_engine::db::sandbox_escape_records as records;
use aft_engine::sandbox_spawn::sandbox_escape::EscapePlan;
use aft_subc::testing::consent::sandbox_escape as escape;
use std::sync::atomic::AtomicU64;

#[cfg(unix)]
#[path = "sandbox_escape_tests/always.rs"]
mod always;
#[cfg(unix)]
#[path = "sandbox_escape_tests/closed_login.rs"]
mod closed_login;
#[path = "sandbox_escape_tests/command_note.rs"]
mod command_note;
#[path = "sandbox_escape_tests/desktop.rs"]
mod desktop;
#[cfg(unix)]
#[path = "sandbox_escape_tests/everyday.rs"]
mod everyday;
#[path = "sandbox_escape_tests/execution.rs"]
mod execution;

#[cfg(unix)]
#[path = "sandbox_escape_tests/head_route.rs"]
mod head_route;
#[cfg(unix)]
#[path = "sandbox_escape_tests/outside_folder.rs"]
mod outside_folder;
#[cfg(unix)]
#[path = "sandbox_escape_tests/outside_targets.rs"]
mod outside_targets;
#[cfg(any(unix, windows))]
#[path = "sandbox_escape_tests/partly_read.rs"]
mod partly_read;
#[cfg(unix)]
#[path = "sandbox_escape_tests/quick_session.rs"]
mod quick_session;
#[cfg(unix)]
#[path = "sandbox_escape_tests/written_paths.rs"]
mod written_paths;

impl FakeState {
    pub(super) fn file_sandbox_request(&mut self, key: String, params: &Value) -> Value {
        let id = match self.asks.get(&key) {
            Some(id) => id.clone(),
            None => {
                self.next_id += 1;
                let id = format!("el_{}", self.next_id);
                self.asks.insert(key, id.clone());
                id
            }
        };
        self.sandbox_requests.insert(id.clone(), params.clone());
        json!({"elicitation_id": id})
    }

    pub(super) fn sandbox_record(&self, id: &str, state: &str, choice: Option<&str>) -> Value {
        let mut record = json!({
            "kind": "sandbox_escape",
            "elicitation_id": id,
            "state": state,
            "sandbox_escape": self.sandbox_requests[id]["sandbox_escape"],
            "answered_device": choice.map(|_| "fixture-device"),
        });
        if let Some(choice) = choice {
            record["answered_choice_id"] = json!(choice);
        }
        record
    }
}

/// A shell path in the card's spelling. On Windows no test starts it.
const TEST_SHELL: &str = if cfg!(windows) {
    r"C:\Windows\System32\cmd.exe"
} else {
    "/bin/sh"
};

static CORR: AtomicU64 = AtomicU64::new(20_000);

#[cfg(any(unix, windows))]
fn head(f: &Fixture) -> RouteIdentity {
    let root = f.ctx.config().project_root.clone().unwrap();
    let mut stamp = stamp("escape-head", "head", None);
    stamp.attributes.agent_id = Some("agent-escape".into());
    let identity = identity(&root, Some(stamp));
    access_grants::register(&identity, &f.ctx).unwrap();
    identity
}

#[cfg(any(unix, windows))]
fn escape_worker(f: &Fixture) -> RouteIdentity {
    let root = f.ctx.config().project_root.clone().unwrap();
    let mut stamp = stamp("escape-worker", "worker", Some("escape-head"));
    stamp.attributes.on_behalf_of_agent = Some("agent-escape".into());
    let worker = identity(&root, Some(stamp));
    access_grants::register(&worker, &f.ctx).unwrap();
    assert!(access_grants::alfonso_worker(&worker));
    // Model-only replies: a worker's escape must still count as having a
    // responder (Cingulate asks its shell questions), not as a route without one.
    assert!(escape::model_only_reply(&worker));
    worker
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_admission_returns_preflight_refusal_without_minting_a_grant() {
    use aft_engine::test_bridge::bash_remote::EscalationGrantStoreTestExt as _;
    use aft_engine::test_bridge::display_data::AppContextTestExt as _;

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    assert!(access_grants::alfonso_worker(&f.worker));
    assert!(f
        .worker
        .scope
        .as_ref()
        .unwrap()
        .attributes
        .on_behalf_of_agent
        .is_none());
    f.ctx
        .update_config(|config| config.sandbox.profile.worker = SandboxMode::Strict);
    let (mut complete, _touch) = submit_scoped_bash(
        &f,
        &f.worker,
        "worker-escape-without-card",
        json!({"command":"true","escape_sandbox":"Check the fixture."}),
    );
    let done = tokio::time::timeout(Duration::from_secs(5), complete.recv())
        .await
        .unwrap()
        .unwrap();
    let response = done.response_for_test();
    assert_eq!(response.data["code"], "sandbox_escape_refused");
    assert_eq!(
        response.data["message"],
        aft_engine::sandbox_spawn::sandbox_escape::NO_CARD
    );
    assert!(response.data.get("sandbox_escape").is_none());
    assert_eq!(f.ctx.escalation_grants().lock().len_for_test(), 0);
    assert!(f.fake.calls("consent.request").is_empty());
}

#[test]
fn sandbox_escape_decode_declines_run_once_without_person_provenance() {
    let cases: Value = serde_json::from_str(include_str!(
        "../../../../src/subc/fixtures/sandbox-escape-v1/cases.json"
    ))
    .unwrap();
    let mut record = cases["report-execution"]["reply"]["result"].clone();
    assert_eq!(
        escape::decode_record(&record).unwrap(),
        Settlement::Allow {
            scope: false,
            by_user: true
        }
    );
    for answerer in [json!("head"), json!("automation"), Value::Null] {
        record["answered_by"] = answerer;
        assert_eq!(
            escape::decode_record(&record).unwrap(),
            Settlement::Refused("sandbox_escape_declined".into())
        );
    }
    record.as_object_mut().unwrap().remove("answered_by");
    record.as_object_mut().unwrap().remove("answered_device");
    assert_eq!(
        escape::decode_record(&record).unwrap(),
        Settlement::Refused("sandbox_escape_declined".into())
    );
    record["answered_device"] = json!(" ");
    assert_eq!(
        escape::decode_record(&record).unwrap(),
        Settlement::Refused("sandbox_escape_declined".into())
    );
    record["answered_by"] = json!("user");
    assert_eq!(
        escape::decode_record(&record).unwrap(),
        Settlement::Allow {
            scope: false,
            by_user: true
        }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_worker_files_with_its_own_scope_and_runs_once_outside_the_sandbox() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    worker_escape(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_worker_gets_configured_scanner_approval_before_its_escape_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    worker_escape(true).await;
}

#[cfg(unix)]
async fn worker_escape(scan: bool) {
    let f = fixture(FakeCingulate::up());
    head(&f);
    let worker = escape_worker(&f);
    let blocked = f.dir.path().join("blocked-fixture");
    let marker = worker.project_root.join("worker-escaped");
    std::fs::write(&blocked, "worker escape output\n").unwrap();
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Off;
        config.sandbox.profile.worker = SandboxMode::Strict;
        config.sandbox.read_deny = vec![blocked.clone()];
        config.bash_permissions = scan;
        config.experimental_bash_background = true;
    });
    f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());
    let command = format!("/bin/cat '{}' >> '{}'", blocked.display(), marker.display());
    let arguments = json!({"command":command, "escape_sandbox":"Read the blocked fixture once.", "background":true});
    assert!(
        escape::preflight_response(&f.executor, &worker, "worker-escape", &arguments).is_none()
    );
    let (mut complete, _touch) = submit_scoped_bash(&f, &worker, "worker-escape", arguments);
    let card_index = if scan { 1 } else { 0 };
    if scan {
        let ask = tokio::select! {
            ask = wait_for_request(&f.fake) => ask,
            done = complete.recv() => panic!("worker escape returned before the scanner ask: {:?}", done.as_ref().map(|done| done.response_for_test())),
        };
        assert_eq!(ask["operation"], "exec", "{ask}");
        assert!(!marker.exists());
        f.fake.answer(
            ask["call_key"].as_str().unwrap(),
            json!({
                "state":"settled", "outcome":"allow_once", "answered_by":"user",
            }),
        );
    }
    let card = tokio::select! {
        card = wait_for_request_at(&f.fake, card_index) => card,
        done = complete.recv() => panic!("worker escape returned before filing: {:?}", done.as_ref().map(|done| done.response_for_test())),
    };
    assert_eq!(
        f.fake.state.lock().unwrap().filing_scopes,
        vec![selector(worker.scope.as_ref().unwrap()); 1 + card_index]
    );
    assert_eq!(card["sandbox_escape"]["escapes_level"], "strict");
    assert_eq!(card["sandbox_escape"]["command"], command);
    assert!(
        !marker.exists(),
        "worker command ran before the card was answered"
    );
    f.fake.answer(
        card["sandbox_escape"]["call_key"].as_str().unwrap(),
        answer(&card, "answered", Some("run_once")),
    );
    let done = tokio::time::timeout(Duration::from_secs(10), complete.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        done.response_for_test().success,
        "{:?}",
        done.response_for_test()
    );
    let terminal = wait_task(&f, &worker, done.response_for_test()).await;
    assert_eq!(terminal.exit_code, Some(0), "{terminal:?}");
    assert_eq!(
        std::fs::read_to_string(marker).unwrap(),
        "worker escape output\n"
    );
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn sandbox_escape_catalog_keeps_the_argument_at_every_level_for_stamped_sessions() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let head = head(&f);
    let worker = escape_worker(&f);
    let schema = |identity| {
        let reply = remote_policy::catalog(json!({}), identity, &f.ctx).unwrap();
        reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "bash")
            .unwrap()["input_schema"]["properties"]
            .clone()
    };
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Off;
        config.sandbox.profile.worker = SandboxMode::Strict;
    });
    let worker_schema = schema(&worker);
    assert_eq!(schema(&head)["escape_sandbox"]["type"], "string");
    assert_eq!(worker_schema["escape_sandbox"]["type"], "string");
    assert!(worker_schema.get("sandbox").is_none());
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Strict;
        config.sandbox.profile.worker = SandboxMode::Off;
    });
    assert_eq!(schema(&head)["escape_sandbox"]["type"], "string");
    assert_eq!(schema(&worker)["escape_sandbox"]["type"], "string");
    assert!(schema(&f.worker).get("escape_sandbox").is_none());
    assert!(escape::preflight_response(
        &f.executor,
        &worker,
        "stale-worker-escape",
        &json!({"command":"true","escape_sandbox":"Check the fixture."}),
    )
    .is_none());
}

/// A head on the `direct` session host. Its replies are not model-only, so its
/// caller receives the scanner's structured asks and may retry with their
/// grants; it is still a session host, so it can file sandbox escape cards.
#[cfg(any(unix, windows))]
fn head_with_host(f: &Fixture) -> RouteIdentity {
    let mut identity = head(f);
    let data = Arc::get_mut(&mut identity.0).unwrap();
    let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal else {
        unreachable!("head fixture has an authenticated route bind");
    };
    *principal_id = Some("direct".into());
    assert!(!escape::model_only_reply(&identity));
    identity
}

/// A classic Model Runner head, bound like the live Broca head: replies are
/// model-only and the route has no elicitation, so nobody on it can answer a
/// shell permission question.
#[cfg(unix)]
fn broca_head(f: &Fixture) -> RouteIdentity {
    let root = f.ctx.config().project_root.clone().unwrap();
    let session = "alfonso:head:agent_broca_fixture";
    let mut scope = stamp(session, "head", None);
    scope.attributes.agent_id = Some("agent_broca_fixture".into());
    let mut identity = identity(&root, Some(scope));
    let data = Arc::get_mut(&mut identity.0).unwrap();
    data.harness = "broca".into();
    data.held_reply = true;
    data.call_keepalive = true;
    data.call_yield = true;
    data.tool_result_body = true;
    if let AuthenticatedPrincipal::RouteBind {
        harness,
        route_channel,
        ..
    } = &mut data.spawn_principal
    {
        *harness = "broca".into();
        *route_channel = 10;
    }
    assert!(identity.run_owner.is_none());
    assert!(!identity.consumer_elicitation_capable);
    assert!(escape::model_only_reply(&identity));
    access_grants::register(&identity, &f.ctx).unwrap();
    identity
}

fn request_plan(request_id: &str, command: &str, cwd: &Path) -> (Response, Value) {
    let arguments = json!({
        "command": command,
        "escape_sandbox": "Read this file with the person's login.",
    });
    let response = Response::error_with_data(
        request_id,
        aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
        aft_engine::sandbox_spawn::sandbox_escape::APPROVAL_REQUIRED,
        json!({"sandbox_escape": EscapePlan {
            grant_id: "esc_test".into(),
            command: command.into(),
            cwd: cwd.into(),
            shell: TEST_SHELL.into(),
            escapes_level: SandboxMode::Strict,
            background: false,
            reason: "Read this file with the person's login.".into(),
            partly_read: false,
        }}),
    );
    (response, arguments)
}

fn held_call(f: &Fixture, identity: &RouteIdentity, arguments: Value) -> HeldCall {
    let corr = CORR.fetch_add(1, Ordering::SeqCst);
    HeldCall {
        reply_deadline: Instant::now() + Duration::from_secs(625),
        identity: identity.clone(),
        tool: "bash".into(),
        arguments,
        request_id: format!("escape-{corr}"),
        executor: f.executor.clone(),
        route: RouteChannel {
            channel: 201,
            epoch: 1,
        },
        corr,
        active: f.active.clone(),
        connection_cancel: f.connection_cancel.clone(),
        drain: drain::ModuleDrainWindow::default(),
        ledger_key: None,
        shell_claim: None,
    }
}

pub(super) async fn wait_for_request(fake: &FakeCingulate) -> Value {
    wait_for_request_at(fake, 0).await
}

async fn wait_for_request_at(fake: &FakeCingulate, index: usize) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(request) = fake.calls("consent.request").into_iter().nth(index) {
                return request;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("consent request was filed")
}

fn answer(request: &Value, state: &str, choice: Option<&str>) -> Value {
    let mut answer = json!({
        "kind": "sandbox_escape",
        "state": state,
        "sandbox_escape": request["sandbox_escape"].clone(),
    });
    if let Some(choice) = choice {
        answer["answered_choice_id"] = json!(choice);
        answer["answered_device"] = json!("fixture-device");
    }
    answer
}

#[derive(Clone, Copy)]
enum Behavior {
    Run,
    Refuse,
    Unknown,
}

struct FlowOptions<'a> {
    state: &'a str,
    choice: Option<&'a str>,
    behavior: Behavior,
    missing_cwd: bool,
    end_program: bool,
    refuse_report: bool,
    interrupted: bool,
}

impl Default for FlowOptions<'_> {
    fn default() -> Self {
        Self {
            state: "answered",
            choice: Some("run_once"),
            behavior: Behavior::Run,
            missing_cwd: false,
            end_program: false,
            refuse_report: false,
            interrupted: false,
        }
    }
}

async fn flow(options: FlowOptions<'_>) -> (Option<Response>, Arc<FakeCingulate>, Fixture) {
    let f = fixture(FakeCingulate::up());
    if options.interrupted {
        interrupt_awaits(&f.fake);
    }
    if options.refuse_report {
        f.fake.state.lock().unwrap().report_refusal = Some("elicitation_not_owner".into());
    }
    let root = f.ctx.config().project_root.clone().unwrap();
    let cwd = if options.missing_cwd {
        f.dir.path().join("gone")
    } else {
        root.clone()
    };
    let marker = f.dir.path().join(format!("marker-{}", options.state));
    let command = format!("printf x >> {}", marker.display());
    let (first, arguments) = request_plan("escape-outcome", &command, &cwd);
    // The programs of a run have fixtures on Unix only.
    #[cfg(windows)]
    assert!(!options.end_program);
    #[cfg(windows)]
    let identity = head(&f);
    #[cfg(unix)]
    let identity = if options.end_program {
        let identity = program_approvals::program(&f, false, "run:escape");
        f.executor
            .register_actor(identity.root.clone(), f.ctx.clone());
        identity
    } else {
        head(&f)
    };
    let call = held_call(&f, &identity, arguments);
    let request_id = call.request_id.clone();
    let fake = f.fake.clone();
    let behavior = options.behavior;
    #[cfg(windows)]
    let target = marker.clone();
    let mut running = tokio::spawn(async move {
        run_with_consent(call, (first, String::new()), move |_route, grants| {
            assert_eq!(grants, ["esc_test"]);
            let result = match behavior {
                Behavior::Run => {
                    #[cfg(unix)]
                    {
                        let output = std::process::Command::new(TEST_SHELL)
                            .arg("-c")
                            .arg(&command)
                            .current_dir(&root)
                            .status()
                            .unwrap();
                        assert!(output.success());
                    }
                    #[cfg(windows)]
                    {
                        use std::io::Write as _;
                        assert!(command.ends_with(target.to_str().unwrap()));
                        assert!(root.is_dir());
                        std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&target)
                            .and_then(|mut file| file.write_all(b"x"))
                            .unwrap();
                    }
                    Some((
                        Response::success(
                            &request_id,
                            json!({"status":"completed", "exit_code":0}),
                        ),
                        String::new(),
                    ))
                }
                Behavior::Refuse => Some((
                    Response::error(
                        &request_id,
                        aft_engine::sandbox_spawn::sandbox_escape::REFUSED_CODE,
                        aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE,
                    ),
                    String::new(),
                )),
                Behavior::Unknown => None,
            };
            async move { result }
        })
        .await
    });
    let request = tokio::select! {
        request = wait_for_request(&fake) => request,
        done = &mut running => panic!("sandbox escape ended before filing: {done:?}"),
    };
    #[cfg(unix)]
    if options.end_program {
        identity.run_scope.get().unwrap().end_for_test();
    }
    fake.answer(
        request["sandbox_escape"]["call_key"].as_str().unwrap(),
        answer(&request, options.state, options.choice),
    );
    let response = tokio::time::timeout(Duration::from_secs(30), &mut running)
        .await
        .expect("settled sandbox escape call")
        .unwrap()
        .map(|result| result.0);
    let should_run = matches!(behavior, Behavior::Run)
        && options.state == "answered"
        && options.choice == Some("run_once")
        && !options.end_program;
    assert_eq!(marker.exists(), should_run);
    (response, fake, f)
}

async fn outcome_case(
    state: &str,
    choice: Option<&str>,
) -> (Option<Response>, Arc<FakeCingulate>, Fixture) {
    flow(FlowOptions {
        state,
        choice,
        ..Default::default()
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_keyed_head_without_run_owner_files_card() {
    use aft_engine::db::call_ledger;

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    let identity = head(&f);
    assert!(identity.run_owner.is_none());
    let call_key = "keyed-head-escape";
    let ledger_key = aft_subc::testing::tool_provider::LedgerEdge::key(&identity, call_key);
    let db = f.ctx.db().unwrap();
    assert!(matches!(
        call_ledger::admit(
            &db.lock().unwrap(),
            &ledger_key,
            "escape-fixture",
            None,
            call_ledger::State::DispatchStarted,
        )
        .unwrap(),
        call_ledger::Admission::New
    ));
    let (_, args) = request_plan("head-escape", "true", &identity.project_root);
    let (done, mut completed) = mpsc::channel(2);
    let (touch, _touched) = mpsc::channel(2);
    {
        let _identity =
            aft_subc::testing::secret_consent::SecretIdentityGuard::install(identity.clone());
        bash::submit_deferred_bash(
            false,
            &f.executor,
            &done,
            &touch,
            &Arc::new(DispatchPathMetrics::new()),
            |req, ctx| {
                request_plan(
                    &req.id,
                    "true",
                    ctx.config().project_root.as_deref().unwrap(),
                )
                .0
            },
            identity.root.clone(),
            identity.project_root.clone(),
            identity.session.clone(),
            "head-escape".into(),
            RouteChannel {
                channel: 201,
                epoch: 1,
            },
            CORR.fetch_add(1, Ordering::SeqCst),
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            args,
            Default::default(),
            bash::BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: identity.scope.clone(),
                late_results: false,
                ledger_carrier: None,
                connection: f.connection_cancel.clone(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            BindTrust::FirstParty,
            identity.spawn_principal.clone(),
            None,
            Some(call_key.into()),
            None,
            None,
            None,
            false,
            false,
            false,
            false,
            remote_policy::RemoteSource::None,
            Instant::now(),
        );
    }
    let card = wait_for_request(&f.fake).await;
    assert_eq!(card["sandbox_escape"]["command"], "true");
    let key = card["sandbox_escape"]["call_key"].as_str().unwrap();
    f.fake
        .answer(key, answer(&card, "answered", Some("decline")));
    tokio::time::timeout(Duration::from_secs(30), async {
        completed.recv().await.expect("permission hold reply");
        completed.recv().await.expect("settled keyed head call");
    })
    .await
    .unwrap();
}

/// Submit a session's bash call through subc, returning the channel on which
/// the deferred bash handler reports completion after dispatch finishes.
#[cfg(unix)]
fn shell_catalog_entry(f: &Fixture, identity: &RouteIdentity) -> Value {
    let reply = remote_policy::catalog(json!({}), identity, &f.ctx).unwrap();
    reply["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "bash")
        .unwrap()
        .clone()
}

#[cfg(unix)]
fn shell_catalog_pin(entry: &Value) -> String {
    let tool: cortexkit_role_tool_provider::catalog::CatalogTool =
        serde_json::from_value(entry.clone()).unwrap();
    tool.schema_pin().encode().unwrap()
}

#[cfg(unix)]
fn submit_scoped_bash(
    f: &Fixture,
    identity: &RouteIdentity,
    request_id: &str,
    arguments: Value,
) -> (
    mpsc::Receiver<bash::BashDeferredCompletion>,
    mpsc::Receiver<ProjectRootId>,
) {
    submit_head_dispatch(f, identity, request_id, arguments, None, |req, ctx| {
        crate::commands::bash::handle(&req, ctx)
    })
}

#[cfg(unix)]
fn submit_head_dispatch(
    f: &Fixture,
    identity: &RouteIdentity,
    request_id: &str,
    arguments: Value,
    schema_pin: Option<String>,
    dispatch: DispatchFn,
) -> (
    mpsc::Receiver<bash::BashDeferredCompletion>,
    mpsc::Receiver<ProjectRootId>,
) {
    let (done, completed) = mpsc::channel(2);
    let (touch, touched) = mpsc::channel(2);
    let worker = access_grants::alfonso_worker(identity);
    let _identity =
        aft_subc::testing::secret_consent::SecretIdentityGuard::install(identity.clone());
    bash::submit_deferred_bash(
        false,
        &f.executor,
        &done,
        &touch,
        &Arc::new(DispatchPathMetrics::new()),
        dispatch,
        identity.root.clone(),
        identity.project_root.clone(),
        identity.session.clone(),
        request_id.into(),
        RouteChannel {
            channel: 201,
            epoch: 1,
        },
        CORR.fetch_add(1, Ordering::SeqCst),
        Flags::new(false, Priority::Interactive, false),
        PROTOCOL_VERSION,
        arguments,
        Default::default(),
        bash::BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: None,
            scope: identity.scope.clone(),
            late_results: false,
            ledger_carrier: None,
            connection: f.connection_cancel.clone(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        },
        BindTrust::FirstParty,
        identity.spawn_principal.clone(),
        None,
        None,
        schema_pin,
        None,
        None,
        worker,
        worker,
        worker,
        false,
        remote_policy::RemoteSource::None,
        Instant::now(),
    );
    (completed, touched)
}

/// A head without a run owner answers the shell scanner's asks itself (its
/// host applies the person's bash allow, ask and deny rules), while Cingulate
/// answers the sandbox escape card. The scanner must ask first, before a card
/// is filed, and the host's scanner approvals must survive the approved escape
/// rerun. Otherwise the approved escape ends in a second permission error that
/// nobody can answer.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_head_scanner_asks_before_the_card_and_keeps_its_approvals() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    let identity = head_with_host(&f);
    assert!(identity.run_owner.is_none());
    let marker = identity.project_root.join("head-escape-marker");
    let command = format!("printf x >> {}", marker.display());
    let arguments = json!({
        "command": command,
        "escape_sandbox": "Write the marker with the person's login.",
        "permissions_requested": true,
    });

    let (mut completed, _touched) =
        submit_scoped_bash(&f, &identity, "head-scanner-escape", arguments.clone());
    let first = tokio::select! {
        done = completed.recv() => done.expect("first head reply"),
        card = wait_for_request(&f.fake) => {
            f.fake.answer(
                card["sandbox_escape"]["call_key"].as_str().unwrap(),
                answer(&card, "answered", Some("run_once")),
            );
            let done = tokio::time::timeout(Duration::from_secs(30), completed.recv())
                .await
                .expect("approved escape settled")
                .expect("approved escape reply");
            panic!(
                "escape card filed before the shell scanner asked; after the person approved \
                 it the call ended with {:?} (marker written: {})",
                done.response_for_test(),
                marker.exists(),
            );
        }
    };
    // The host sees the scanner's asks before any card is filed. A host whose
    // deny rule matches stops here: nothing ran and no escape approval was spent.
    let response = first.response_for_test();
    assert_eq!(
        response.data["code"],
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "{response:?}"
    );
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(!marker.exists());

    // The host approves and retries with the scanner's grants. A forged escape
    // grant from the host is ignored: the escape still needs the person's card.
    let asks: Vec<crate::bash_permissions::PermissionAsk> =
        serde_json::from_value(response.data["asks"].clone()).unwrap();
    let mut grants = bash::permission_grants_for_retry(&asks);
    grants.push("esc_forged".into());
    let mut retry = arguments;
    retry["permissions_granted"] = json!(grants);
    let (mut completed, _touched) =
        submit_scoped_bash(&f, &identity, "head-scanner-escape-retry", retry);
    let card = tokio::select! {
        card = wait_for_request(&f.fake) => card,
        done = completed.recv() => panic!(
            "the approved retry ended before filing an escape card: {:?}",
            done.as_ref().map(|done| done.response_for_test())
        ),
    };
    assert_eq!(card["sandbox_escape"]["command"], command);
    f.fake.answer(
        card["sandbox_escape"]["call_key"].as_str().unwrap(),
        answer(&card, "answered", Some("run_once")),
    );
    let done = tokio::time::timeout(Duration::from_secs(30), completed.recv())
        .await
        .expect("approved escape settled")
        .expect("approved escape reply");
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "x");
    assert_eq!(f.fake.calls("consent.request").len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_broca_classic_head_files_one_card_and_preserves_refusals() {
    use crate::{config_resolve, db::call_ledger, harness::Harness};
    use aft_engine::sandbox_spawn::{
        clear_sandbox_spawn_test_seam, install_sandbox_spawn_test_seam,
        sandbox_spawn_test_observations, RequestedSandboxTier,
    };

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let root = f.ctx.config().project_root.clone().unwrap();
    let resolved = config_resolve::resolve_config_for_mode(
        &[config_resolve::ConfigTier {
            tier: "user".into(),
            source: "user/aft.jsonc".into(),
            doc: r#"{"github":{"shim":true},"sandbox":{"profile":{"head":"credentials"}}}"#.into(),
        }],
        Some(&Harness::Runner),
        config_resolve::ConfigMode::Subc(None),
    );
    assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
    f.ctx.update_config(|config| {
        let storage = config.storage_dir.clone();
        *config = resolved.config;
        config.project_root = Some(root.clone());
        config.storage_dir = storage;
    });
    let config = f.ctx.config();
    assert!(config.github.shim);
    assert_eq!(config.sandbox.profile.head, SandboxMode::Credentials);
    assert_eq!(config.sandbox.escape, SandboxEscape::Ask);
    assert!(!config.bash_permissions);

    let identity = broca_head(&f);
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Off);
    let shell = shell_catalog_entry(&f, &identity);
    assert_eq!(
        shell["input_schema"]["properties"]["escape_sandbox"]["type"],
        "string"
    );
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Credentials);
    install_sandbox_spawn_test_seam(root.clone());

    let call_key = "broca-first-card";
    let ledger_key = tool_provider::LedgerEdge::key(&identity, call_key);
    let db = f.ctx.db().unwrap();
    assert!(matches!(
        call_ledger::admit(
            &db.lock().unwrap(),
            &ledger_key,
            "escape-fixture",
            None,
            call_ledger::State::DispatchStarted,
        )
        .unwrap(),
        call_ledger::Admission::New
    ));
    let arguments = json!({
        "command": "echo first-card",
        "description": "Testing the Run once card",
        "escape_sandbox": "Test of the sandbox escape card: Run once",
        "wait": true,
    });
    let (done, mut completed) = mpsc::channel(2);
    let (touch, _touched) = mpsc::channel(2);
    {
        let _identity =
            aft_subc::testing::secret_consent::SecretIdentityGuard::install(identity.clone());
        let ask_route = access_grants::ask_route_for_call(&identity, "bash", &arguments);
        assert!(matches!(ask_route, AskRoute::Consent { .. }));
        let _ask_route = crate::access_policy::ask_route_guard(Some(ask_route));
        bash::submit_deferred_bash(
            false,
            &f.executor,
            &done,
            &touch,
            &Arc::new(DispatchPathMetrics::new()),
            |req, ctx| crate::commands::bash::handle(&req, ctx),
            identity.root.clone(),
            root.clone(),
            identity.session.clone(),
            "broca-first-card".into(),
            RouteChannel {
                channel: 10,
                epoch: 1,
            },
            212,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            arguments,
            Default::default(),
            bash::BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: identity.scope.clone(),
                late_results: true,
                ledger_carrier: None,
                connection: f.connection_cancel.clone(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            BindTrust::FirstParty,
            identity.spawn_principal.clone(),
            None,
            Some(call_key.into()),
            Some(shell_catalog_pin(&shell)),
            None,
            None,
            false,
            false,
            false,
            true,
            remote_policy::RemoteSource::None,
            Instant::now(),
        );
    }

    let held = tokio::time::timeout(Duration::from_secs(10), completed.recv())
        .await
        .expect("permission hold marker")
        .unwrap();
    assert_eq!(held.text_for_test(), None);
    let card = tokio::select! {
        card = wait_for_request(&f.fake) => card,
        done = completed.recv() => panic!("expected a sandbox escape card, got {:?}",
            done.as_ref().and_then(|done| done.text_for_test())),
    };
    assert_eq!(card["kind"], "sandbox_escape");
    assert_eq!(card["sandbox_escape"]["command"], "echo first-card");
    assert_eq!(card["sandbox_escape"]["escapes_level"], "credentials");
    let card_key = card["sandbox_escape"]["call_key"].as_str().unwrap();
    assert!(completed.try_recv().is_err());
    assert!(f.fake.calls("consent.report_execution").is_empty());
    assert!(sandbox_spawn_test_observations(&root).is_empty());
    f.fake
        .answer(card_key, answer(&card, "answered", Some("run_once")));
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["exit_code"], 0);
    assert_eq!(
        done.text_for_test().unwrap().matches("first-card").count(),
        1
    );
    assert_eq!(execution::wait_for_report(&f.fake).await.len(), 1);
    let launched = sandbox_spawn_test_observations(&root);
    assert_eq!(launched.len(), 1);
    assert_eq!(launched[0].requested_tier, RequestedSandboxTier::Host);

    let invoke = |command: &str, escape: bool| {
        let mut args = json!({"command": command, "wait": true});
        if escape {
            args["escape_sandbox"] = json!("Check permissions before a host launch.");
        }
        let _ask_route = crate::access_policy::ask_route_guard(Some(
            access_grants::ask_route_for_call(&identity, "bash", &args),
        ));
        submit_scoped_bash(&f, &identity, "broca-permission-control", args).0
    };

    let ordinary = escape_reply(invoke("echo ordinary", false)).await;
    let launched = sandbox_spawn_test_observations(&root);
    assert_eq!(launched.len(), 2);
    assert_eq!(launched[1].requested_tier, RequestedSandboxTier::Native);
    clear_sandbox_spawn_test_seam(&root);
    let ordinary_response = ordinary.response_for_test();
    // The unit binary cannot re-exec as an AFT sandbox launcher: macOS refuses
    // the plan as unavailable, and Linux starts the launcher, which rejects its
    // arguments and exits non-zero. Either way the ordinary call reached the
    // native plan without a host permission ask.
    if ordinary_response.success {
        if ordinary_response.data["exit_code"] == 0 {
            let text = ordinary.text_for_test();
            assert!(
                text.as_deref()
                    .is_some_and(|text| text.contains("ordinary")),
                "{ordinary_response:?} {text:?}"
            );
        }
    } else {
        assert_eq!(
            ordinary_response.data["code"], "sandbox_unavailable",
            "{ordinary_response:?}"
        );
    }

    let outside = f.dir.path().join("elsewhere.txt");
    let outside_cmd = format!("cat '{}'", outside.display());
    f.ctx.update_config(|cfg| {
        cfg.file_access.outside_project = crate::config::OutsideProject::Refuse
    });
    let refused = escape_reply(invoke(&outside_cmd, true)).await;
    assert_eq!(
        refused.response_for_test().data["code"],
        "path_outside_root"
    );

    f.ctx
        .update_config(|cfg| cfg.file_access.outside_project = crate::config::OutsideProject::Ask);
    // The card stands for the outside read too.
    decline_escape(&f, 1, invoke(&outside_cmd, true)).await;

    let denied = root.join("private.txt");
    std::fs::write(&denied, "fixture denied by policy").unwrap();
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny = vec![denied.clone()]);
    let floor = escape_reply(invoke(&format!("cat '{}'", denied.display()), true)).await;
    assert_eq!(floor.response_for_test().data["code"], "path_access_denied");

    // The card decides about a command that AFT can't read.
    decline_escape(&f, 2, invoke("echo '", true)).await;

    f.ctx.update_config(|cfg| cfg.bash_permissions = true);
    let configured = escape_reply(invoke("echo requires-approval", true)).await;
    assert_eq!(
        configured.response_for_test().data["code"],
        crate::protocol::ERROR_PERMISSION_REQUIRED,
    );
    assert_eq!(configured.text_for_test().unwrap(),
        "Permission required to run echo requires-approval. This session cannot approve shell permissions. The command was not run.");

    assert_eq!(f.fake.calls("consent.request").len(), 3);
    let db = db.lock().unwrap();
    let entry = records::get(&db, card_key).unwrap().unwrap();
    assert_eq!(entry.decision, "run_once");
    assert_eq!(entry.exit_code, Some(0));
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM sandbox_escape_records", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 3);
}

/// Submit one head's bash call with the ask route that tool dispatch installs
/// for it, and return its reply. Fails if a sandbox escape card is filed first.
#[cfg(unix)]
async fn head_bash_reply(
    f: &Fixture,
    identity: &RouteIdentity,
    request_id: &str,
    arguments: Value,
) -> bash::BashDeferredCompletion {
    let mut completed = {
        let _ask_route = crate::access_policy::ask_route_guard(Some(
            access_grants::ask_route_for_call(identity, "bash", &arguments),
        ));
        submit_scoped_bash(f, identity, request_id, arguments).0
    };
    tokio::select! {
        done = completed.recv() => done.expect("head bash reply"),
        card = wait_for_request(&f.fake) => panic!(
            "{request_id}: a sandbox escape card was filed before the outside-project check: {card}"
        ),
    }
}

#[cfg(unix)]
async fn unreadable_outside_escape(
    outside_project: crate::config::OutsideProject,
    protected: bool,
) -> bash::BashDeferredCompletion {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let outside = f.dir.path().join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Credentials;
        config.file_access.outside_project = outside_project;
        if protected {
            config.sandbox.read_deny.push(outside.clone());
        }
    });
    let reply = head_bash_reply(
        &f,
        &broca_head(&f),
        "unreadable-outside-escape",
        json!({
            "command": format!("sed -n 'e :' f; cat '{}'", outside.display()),
            "escape_sandbox": "Check permissions before a host launch.",
        }),
    )
    .await;
    assert!(f.fake.calls("consent.request").is_empty());
    reply
}

/// The card stands for the outside folder that AFT knows and for those that it
/// may have missed, so it comes even when escapes may run without a card. A
/// login file in such a command still refuses it.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_unreadable_outside_command_always_gets_the_card() {
    use aft_engine::sandbox_spawn::sandbox_escape::{CARD_COVERS_OUTSIDE, REQUIRED_CODE};
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    f.ctx.update_config(|cfg| cfg.bash_permissions = false);
    let outside = f.dir.path().join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    let reply = |command: &str| {
        escape_preflight_reply(
            &f,
            true,
            json!({
                "command": command,
                "escape_sandbox": "Check permissions before a host launch.",
            }),
        )
    };
    for command in [
        format!("sed -n 'e :' f; cat '{}'", outside.display()),
        "echo '".into(),
        "source .venv/bin/activate; python test.py".into(),
        "cd \"$DIR\"; make test".into(),
    ] {
        let reply = reply(&command);
        assert_eq!(reply.data["code"], REQUIRED_CODE, "{command}: {reply:?}");
        assert_eq!(reply.data[CARD_COVERS_OUTSIDE], true, "{command}");
    }
    let login = reply("sed -n 'e :' f; cat ~/.kube/config");
    assert_ne!(login.data["code"], REQUIRED_CODE, "{login:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_unreadable_outside_refuse_keeps_path_denial() {
    let reply = unreadable_outside_escape(crate::config::OutsideProject::Refuse, false).await;
    let response = reply.response_for_test();
    assert_eq!(response.data["code"], "path_outside_root", "{response:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_unreadable_protected_path_is_refused_before_any_card() {
    let reply = unreadable_outside_escape(crate::config::OutsideProject::Ask, true).await;
    let response = reply.response_for_test();
    assert_eq!(response.data["code"], "path_access_denied", "{response:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_broca_checks_recursive_operands_before_the_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = broca_head(&f);
    let root = &identity.project_root;
    let private = root.join("private");
    let public = root.join("public");
    let assets = root.join("assets");
    for folder in [&private, &public, &assets] {
        std::fs::create_dir(folder).unwrap();
    }
    let denied = private.join("denied.txt");
    let visible = private.join("x");
    std::fs::File::create(&denied).unwrap();
    std::fs::File::create(&visible).unwrap();
    std::fs::File::create(assets.join("x")).unwrap();
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.sandbox.read_deny = vec![denied];
    });
    assert!(!f.ctx.config().bash_permissions);

    let arguments = |command: String| json!({"command": command, "escape_sandbox": "Check the sandbox escape policy."});
    let refused = head_bash_reply(
        &f,
        &identity,
        "recursive-denied",
        arguments(format!(
            "cp -r '{}' '{}'",
            private.display(),
            public.display()
        )),
    )
    .await;
    assert_eq!(
        refused.response_for_test().data["code"],
        "path_access_denied"
    );
    assert!(f.fake.calls("consent.request").is_empty());

    let refused = head_bash_reply(
        &f,
        &identity,
        "recursive-denied-root-destination",
        arguments("cp -r private .".to_owned()),
    )
    .await;
    assert_eq!(
        refused.response_for_test().data["code"],
        "path_access_denied"
    );
    assert!(f.fake.calls("consent.request").is_empty());

    for (index, (id, command)) in [
        (
            "recursive-public",
            format!("cp -r '{}' '{}'", assets.display(), public.display()),
        ),
        ("recursive-root-destination", "cp -r assets .".to_owned()),
        (
            "single-file",
            format!("cp '{}' '{}'", visible.display(), public.display()),
        ),
        ("cwd-only", format!("cd '{}' && pwd", private.display())),
    ]
    .into_iter()
    .enumerate()
    {
        let arguments = arguments(command);
        let completed = {
            let _route = crate::access_policy::ask_route_guard(Some(
                access_grants::ask_route_for_call(&identity, "bash", &arguments),
            ));
            submit_scoped_bash(&f, &identity, id, arguments).0
        };
        decline_escape(&f, index, completed).await;
    }
    assert!(public.read_dir().unwrap().next().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_checks_generic_arguments_before_the_card() {
    use crate::config::OutsideProject;

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let root = f.ctx.config().project_root.clone().unwrap();
    let denied = root.join("private/key");
    let ordinary_outside = f.dir.path().join("elsewhere.txt");
    let database = f.ctx.config().storage_dir.clone().unwrap().join("aft.db");
    assert!(ordinary_outside.is_file());
    assert!(database.is_file());
    // Unquoted, so the direct route's one granted pattern covers the
    // scanner's ask: a quoted word gets a second, unquoted pattern as well.
    let read_outside = format!("head {}", ordinary_outside.display());
    let read_database = format!("head {}", database.display());
    for command in [&read_outside, &read_database] {
        assert!(!command[5..].contains(|c: char| c.is_whitespace() || "'\"$\\".contains(c)));
    }
    std::fs::create_dir(root.join("private")).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("staging/src")).unwrap();
    let denied_landing = root.join("staging/src/key");
    std::fs::write(&denied_landing, "fixture").unwrap();
    std::fs::write(&denied, "fixture").unwrap();
    std::fs::write(root.join("README.md"), "fixture").unwrap();
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.sandbox.read_deny = vec![denied, denied_landing];
    });

    let mut mismatches = Vec::new();
    for (route, identity) in [("broca", broca_head(&f)), ("direct", head_with_host(&f))] {
        for mode in [OutsideProject::Ask, OutsideProject::Refuse] {
            f.ctx
                .update_config(|cfg| cfg.file_access.outside_project = mode);
            for (command, expected) in [
                ("rg pattern private", "path_access_denied"),
                ("head -c 100 private/key", "path_access_denied"),
                (r#"head "$file" private/key"#, "path_access_denied"),
                ("sort --files0-from=private/key", "path_access_denied"),
                ("tail -n1 ./private/key", "path_access_denied"),
                ("tree private", "path_access_denied"),
                ("cp -r src staging", "path_access_denied"),
                ("cp -r private .", "path_access_denied"),
                ("rg pattern .", "path_access_denied"),
                (&read_database, "path_access_denied"),
                (&read_outside, "sandbox_escape_declined"),
                ("rg TODO src", "sandbox_escape_declined"),
                ("cp -r --target-directory=. src", "sandbox_escape_declined"),
                ("head README.md", "sandbox_escape_declined"),
                (r#"head "$file""#, "sandbox_escape_declined"),
                ("python3 tools/$SCRIPT.py", "sandbox_escape_declined"),
                ("python3 */$SCRIPT.py", "sandbox_escape_declined"),
                ("python3 */$SCRIPT.py private/key", "path_access_denied"),
            ] {
                let index = f.fake.calls("consent.request").len();
                let mut arguments = json!({
                    "command": command,
                    "escape_sandbox": "Check the sandbox escape policy.",
                });
                if route == "direct" {
                    // This route's host already approved the scanner's exact command pattern.
                    arguments["permissions_granted"] = json!([command]);
                }
                let id = CORR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut completed = {
                    let _route = crate::access_policy::ask_route_guard(Some(
                        access_grants::ask_route_for_call(&identity, "bash", &arguments),
                    ));
                    submit_scoped_bash(&f, &identity, &format!("argument-{id}"), arguments).0
                };
                let done = tokio::select! {
                    reply = completed.recv() => reply.expect("head bash reply"),
                    card = wait_for_request_at(&f.fake, index) => {
                        assert_eq!(card["kind"], "sandbox_escape", "{card}");
                        assert_eq!(card["sandbox_escape"]["command"], command);
                        f.fake.answer(
                            card["sandbox_escape"]["call_key"].as_str().unwrap(),
                            answer(&card, "answered", Some("decline")),
                        );
                        escape_reply(completed).await
                    }
                };
                let response = done.response_for_test();
                let actual = response.data["code"].as_str().unwrap();
                println!("{route} {mode:?} {command}: {actual}");
                if actual != expected {
                    mismatches.push(format!(
                        "{route} {mode:?} {command}: expected {expected}, got {response:?}"
                    ));
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[cfg(unix)]
fn escape_argument_fixture() -> Fixture {
    let f = fixture(FakeCingulate::up());
    let root = f.ctx.config().project_root.clone().unwrap();
    std::fs::create_dir(root.join("private")).unwrap();
    let denied = root.join("private/key");
    std::fs::write(&denied, "fixture").unwrap();
    std::fs::write(root.join("README.md"), "fixture").unwrap();
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.sandbox.read_deny = vec![denied];
    });
    f
}

#[cfg(unix)]
fn escape_preflight_reply(f: &Fixture, no_responder: bool, arguments: Value) -> Response {
    let identity = if no_responder {
        broca_head(f)
    } else {
        head_with_host(f)
    };
    let _route = crate::access_policy::ask_route_guard(Some(access_grants::ask_route_for_call(
        &identity, "bash", &arguments,
    )));
    let id = CORR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::bash_permissions::with_no_shell_permission_responder(no_responder, || {
        actual_bash(
            bash_request(&identity, &format!("argument-preflight-{id}"), arguments),
            &identity,
            &f.ctx,
        )
    })
}

/// A command the reader cannot follow reaches the card as written, also on a
/// route without a shell-permission responder. That route once kept the
/// unreadable ask, which nobody there can answer, so the command was refused.
/// The rule for every route is that protected paths are refused and the card
/// decides about everything else. Only configured shell permissions still ask
/// first.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_unreadable_bash_reaches_the_card_unless_shell_permissions_ask() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let mut mismatches = Vec::new();
    for (no_responder, bash_permissions, expected) in [
        (
            false,
            false,
            aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
        ),
        (
            true,
            false,
            aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
        ),
        (true, true, "permission_required"),
    ] {
        f.ctx
            .update_config(|cfg| cfg.bash_permissions = bash_permissions);
        for command in ["echo sample '", "PATH=$other; cat README.md"] {
            let reply = escape_preflight_reply(
                &f,
                no_responder,
                json!({
                    "command": command,
                    "permissions_granted": [command],
                    "escape_sandbox": "Check the sandbox escape policy.",
                }),
            );
            if reply.data["code"] != expected {
                mismatches.push(format!(
                    "no_responder={no_responder}, bash_permissions={bash_permissions}, {command}: expected {expected}, got {reply:?}"
                ));
            }
        }
    }
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// Inline code goes to the card as written, unless a protected path is
/// written in it.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_sends_inline_code_to_the_card_unless_it_writes_a_protected_path() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let mut mismatches = Vec::new();
    for no_responder in [false, true] {
        for bash_permissions in [false, true] {
            f.ctx
                .update_config(|cfg| cfg.bash_permissions = bash_permissions);
            // With shell permissions configured, their question is answered
            // first; otherwise the card decides.
            let inline = if bash_permissions {
                "permission_required"
            } else {
                aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE
            };
            for (command, expected) in [
                ("npm exec --call='head private/key'", "path_access_denied"),
                ("npm exec -c 'head private/key'", "path_access_denied"),
                ("node --eval 'console.log(1)'", inline),
                ("node -e 'console.log(1)'", inline),
                ("node --inspect-port 9229 -e 'console.log(1)'", inline),
                ("python3 -c 'print(1)'", inline),
                (r#"python3 -u "tools/$SCRIPT.py""#, inline),
                ("python3 ./$x -c 'print(1)'", inline),
                ("python3 $X", inline),
                (r#"python3 "$X""#, inline),
                ("python3 -$X", inline),
                ("python3 -X tools/$SETTING -c 'print(1)'", inline),
                ("deno eval 'console.log(1)'", inline),
                ("deno ev$X 'console.log(1)'", inline),
                ("env npm_config_call=fixture npm exec -- true", inline),
                ("env -S 'node -e 1'", inline),
                ("git log --ext-diff", inline),
                ("make --eval='fixture: ; @true'", inline),
                ("sh -c 'head private/key'", "path_access_denied"),
            ] {
                let reply = escape_preflight_reply(
                    &f,
                    no_responder,
                    json!({
                        "command": command,
                        "escape_sandbox": "Check the sandbox escape policy.",
                    }),
                );
                if reply.data["code"] != expected {
                    mismatches.push(format!(
                        "no_responder={no_responder}, bash_permissions={bash_permissions}, {command}: expected {expected}, got {reply:?}"
                    ));
                }
            }
        }
    }
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_plain_git_format_keeps_the_shell_permission_question() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    f.ctx.update_config(|cfg| cfg.bash_permissions = true);
    for no_responder in [false, true] {
        let reply = escape_preflight_reply(
            &f,
            no_responder,
            json!({
                "command": "git log --format=%H",
                "escape_sandbox": "Check the sandbox escape policy.",
            }),
        );
        assert_eq!(reply.data["code"], "permission_required", "{reply:?}");
        assert!(reply.data.get("sandbox_escape").is_none(), "{reply:?}");
    }
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_checks_literal_arguments_of_unreadable_bash_heads() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let root = &broca_head(&f).project_root;
    let variable_head = format!(r#""$PROGRAM" '{}'/private/key"#, root.display());
    let mut mismatches = Vec::new();
    for no_responder in [false, true] {
        for bash_permissions in [false, true] {
            f.ctx
                .update_config(|cfg| cfg.bash_permissions = bash_permissions);
            for command in [
                variable_head.as_str(),
                "$(which head) private/key",
                "${P:-head} private/key",
                r#""$PROGRAM" private"#,
            ] {
                let reply = escape_preflight_reply(
                    &f,
                    no_responder,
                    json!({
                        "command": command,
                        "env": {"PROGRAM": "head"},
                        "escape_sandbox": "Check the sandbox escape policy.",
                    }),
                );
                if reply.data["code"] != "path_access_denied" {
                    mismatches.push(format!(
                        "no_responder={no_responder}, bash_permissions={bash_permissions}, {command}: {reply:?}"
                    ));
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_checks_literal_tar_operands_with_unreadable_options() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let mut mismatches = Vec::new();
    for no_responder in [false, true] {
        for bash_permissions in [false, true] {
            f.ctx
                .update_config(|cfg| cfg.bash_permissions = bash_permissions);
            for command in [
                "tar -c -L --no-recursion -f public.tar private",
                "tar -c -X --no-recursion -f public.tar private",
            ] {
                let reply = escape_preflight_reply(
                    &f,
                    no_responder,
                    json!({
                        "command": command,
                        "escape_sandbox": "Check the sandbox escape policy.",
                    }),
                );
                if reply.data["code"] != "path_access_denied" {
                    mismatches.push(format!(
                        "no_responder={no_responder}, bash_permissions={bash_permissions}, {command}: {reply:?}"
                    ));
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_checks_bash_file_urls_before_the_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let root = f.ctx.config().project_root.clone().unwrap();
    let root = root.to_str().unwrap();
    assert!(!root.contains(|c: char| c.is_whitespace() || "'\"$\\%?#".contains(c)));
    check_file_url_refusals(
        &f,
        "bash",
        &[
            (
                format!("curl file://{root}/private/key"),
                "path_access_denied",
            ),
            (
                format!("curl FILE://localhost{root}/private/key"),
                "path_access_denied",
            ),
            (
                format!("curl file:{root}/private/key"),
                "path_access_denied",
            ),
            (
                format!("curl --url=file://{root}/private/%6bey"),
                "path_access_denied",
            ),
            // A guessed short-option split that decodes is still checked.
            (
                format!("rg -efile://{root}/private/key x"),
                "path_access_denied",
            ),
        ],
    );

    f.ctx.update_config(|cfg| cfg.bash_permissions = false);
    for identity in [broca_head(&f), head_with_host(&f)] {
        for command in [
            format!("curl file://{root}/README.md"),
            "curl https://example.invalid/artifact".into(),
            // The guessed split `file:` inside the pattern `profile:` is no URL.
            "rg -eprofile: README.md".into(),
            // Another machine's file, or a URL that does not decode, names no
            // local path; the card shows it as written.
            format!("curl file://other.example{root}/README.md"),
            format!("curl file://{root}/README%2.md"),
            "rg x file://other.example/x".into(),
        ] {
            let arguments = json!({
                "command": command,
                "permissions_granted": [command],
                "escape_sandbox": "Check the sandbox escape policy.",
            });
            let id = CORR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let index = f.fake.calls("consent.request").len();
            let completed = {
                let _route = crate::access_policy::ask_route_guard(Some(
                    access_grants::ask_route_for_call(&identity, "bash", &arguments),
                ));
                submit_scoped_bash(&f, &identity, &format!("file-url-{id}"), arguments).0
            };
            decline_escape(&f, index, completed).await;
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_checks_a_bash_file_url_word_also_as_a_filename() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let root = f.ctx.config().project_root.clone().unwrap();
    // `head` opens `file:/key` as `key` inside the folder `file:`, which links
    // to the protected folder, although the URL reading names only `/key`.
    std::os::unix::fs::symlink("private", root.join("file:")).unwrap();
    check_file_url_refusals(
        &f,
        "bash",
        &[
            ("head file:/key".into(), "path_access_denied"),
            ("head file:///key".into(), "path_access_denied"),
        ],
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_checks_a_bash_network_url_word_also_as_a_filename() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let root = f.ctx.config().project_root.clone().unwrap();
    // `head` opens `https://key` as `key` inside the folder `https:`, while
    // `curl` reads the same word from the network. Here that folder links to
    // the protected folder for some schemes and is a plain folder holding a
    // protected file for others.
    let mut denied = vec![root.join("private/key")];
    let mut cases = Vec::new();
    for (scheme, linked) in [
        ("http", true),
        ("https", true),
        ("ftp", true),
        ("ssh", false),
        ("git", false),
        ("sftp", false),
    ] {
        let folder = root.join(format!("{scheme}:"));
        if linked {
            std::os::unix::fs::symlink("private", &folder).unwrap();
        } else {
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("key"), "fixture").unwrap();
            denied.push(folder.join("key"));
        }
        cases.push((format!("head {scheme}://key"), "path_access_denied"));
    }
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny = denied.clone());
    check_file_url_refusals(&f, "bash", &cases);
}

#[cfg(unix)]
fn check_file_url_refusals(f: &Fixture, shell: &str, cases: &[(String, &str)]) {
    let mut mismatches = Vec::new();
    for no_responder in [false, true] {
        for bash_permissions in [false, true] {
            f.ctx
                .update_config(|cfg| cfg.bash_permissions = bash_permissions);
            for (command, expected) in cases {
                let reply = escape_preflight_reply(
                    f,
                    no_responder,
                    json!({
                        "command": command,
                        "shell": shell,
                        "permissions_granted": [command],
                        "escape_sandbox": "Check the sandbox escape policy.",
                    }),
                );
                if reply.data["code"] != *expected || reply.data.get("sandbox_escape").is_some() {
                    mismatches.push(format!(
                        "no_responder={no_responder}, bash_permissions={bash_permissions}, {command}: expected {expected}, got {reply:?}"
                    ));
                }
            }
        }
    }
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_checks_literal_powershell_arguments_before_the_card() {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    // The test only reaches preflight; it needs a discoverable pwsh, not a
    // PowerShell installation. Set PATH only in the isolated test process.
    const CHILD: &str = "AFT_TEST_POWERSHELL_ESCAPE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let bin = tempfile::tempdir().unwrap();
        let pwsh = bin.path().join("pwsh");
        std::fs::write(&pwsh, "#!/bin/sh\nexit 91\n").unwrap();
        std::fs::set_permissions(&pwsh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("sandbox_escape_checks_literal_powershell_arguments_before_the_card")
            .env(CHILD, "1")
            .env("PATH", path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let root = &broca_head(&f).project_root;
    std::fs::write(root.join("patterns.txt"), "fixture").unwrap();
    std::fs::write(root.join(r"C:\project\patterns.txt"), "fixture").unwrap();
    std::fs::create_dir(root.join("docs")).unwrap();
    std::fs::write(root.join("docs/a.md"), "fixture").unwrap();
    let absolute = format!("Get-Content '{}/private/key'", root.display());
    let mut mismatches = Vec::new();
    for no_responder in [false, true] {
        let allowed = "sandbox_escape_required";
        for (command, expected) in [
            (absolute.as_str(), "path_access_denied"),
            ("'private/key' | Get-Content", "path_access_denied"),
            ("$file | Get-Content", allowed),
            ("Get-Date | Out-String", allowed),
            ("Get-Content private/key # don’t", "path_access_denied"),
            ("Get-ChildItem private", "path_access_denied"),
            (
                "Get-Content -Path private/key,$env:OTHER",
                "path_access_denied",
            ),
            ("Get-Content README.md,private/key", "path_access_denied"),
            ("Get-Content README.md,'private/key'", "path_access_denied"),
            (
                r#"Get-Content 'README.md',"private/key""#,
                "path_access_denied",
            ),
            ("Get-Content README.md, 'private/key'", "path_access_denied"),
            (
                "Get-Content 'README.md' , private/key",
                "path_access_denied",
            ),
            (
                "Get-Content -Path:README.md,'private/key'",
                "path_access_denied",
            ),
            (
                r#"Get-Content @('README.md', "private/key")"#,
                "path_access_denied",
            ),
            (
                "Get-Content @('README.md'; 'private/key')",
                "path_access_denied",
            ),
            (
                "Get-Content ('README.md', 'private/key')",
                "path_access_denied",
            ),
            ("Get-Content ('README.md', 'docs/a.md')", allowed),
            ("Get-Content ('README.md', $file)", allowed),
            ("Get-Content README.md,$file", allowed),
            (r#"Get-Content README.md,"$file""#, allowed),
            ("Get-Content README.md,$('docs/a.md')", allowed),
            ("Get-Content @('README.md', $file)", allowed),
            ("Get-Content @files", allowed),
            ("Get-Content README.md,'docs/a.md'", allowed),
            ("Get-Content @('README.md', 'docs/a.md')", allowed),
            ("Get-Content 'README.md,private/key'", "path_access_denied"),
            ("& $env:PROGRAM private/key", "path_access_denied"),
            ("rg -fprivate/key README.md", "path_access_denied"),
            ("rg -ofprivate/key README.md", "path_access_denied"),
            ("rg -fpatterns.txt README.md", allowed),
            ("rg --file patterns.txt README.md", allowed),
            (r"rg --file=C:\project\patterns.txt README.md", allowed),
            ("rg --file='private/key' README.md", "path_access_denied"),
            ("rg --file=C:patterns.txt README.md", allowed),
            ("curl 'https://example.com/artifact?format=txt'", allowed),
            ("curl --url=https://example.com/artifact", allowed),
            (r#"curl "https://example.com/$artifact""#, allowed),
            ("Get-Content $env:FILE", allowed),
            ("Get-Content README.md", allowed),
        ] {
            let reply = escape_preflight_reply(
                &f,
                no_responder,
                json!({
                    "command": command,
                    "shell": "powershell",
                    "permissions_granted": [command],
                    "escape_sandbox": "Check the sandbox escape policy.",
                }),
            );
            if reply.data["code"] != expected
                || (expected == "sandbox_escape_required"
                    && reply.data["sandbox_escape"]["command"] != command)
            {
                mismatches.push(format!(
                    "no_responder={no_responder}, {command}: expected {expected}, got {reply:?}"
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    // A native program that does not parse URLs opens `https://key` as `key`
    // inside the folder `https:`, here a link to the protected folder, and
    // `ssh://key` inside the plain folder `ssh:`, here holding a protected
    // file.
    std::os::unix::fs::symlink("private", root.join("https:")).unwrap();
    std::fs::create_dir(root.join("ssh:")).unwrap();
    std::fs::write(root.join("ssh:/key"), "fixture").unwrap();
    let ssh_key = root.join("ssh:/key");
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny.push(ssh_key.clone()));
    let root = root.display();
    check_file_url_refusals(
        &f,
        "powershell",
        &[
            ("head https://key".into(), "path_access_denied"),
            ("head --file=https://key".into(), "path_access_denied"),
            ("head ssh://key".into(), "path_access_denied"),
            (
                format!("Invoke-WebRequest file://{root}/private/key"),
                "path_access_denied",
            ),
            (
                format!("rg -efile://{root}/private/key README.md"),
                "path_access_denied",
            ),
        ],
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_broca_checks_links_even_with_a_proven_copy_landing() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = broca_head(&f);
    let root = &identity.project_root;
    let assets = root.join("assets");
    let denied_folder = root.join("private");
    let linked_folder = root.join("linked-folder");
    for folder in [&assets, &denied_folder, &linked_folder] {
        std::fs::create_dir(folder).unwrap();
    }
    std::fs::write(assets.join("logo.txt"), "asset").unwrap();
    let denied_file = linked_folder.join("denied.txt");
    std::fs::write(&denied_file, "fixture denied by policy").unwrap();
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.sandbox.read_deny = vec![denied_folder.clone(), denied_file];
    });
    assert!(!f.ctx.config().bash_permissions);

    let arguments = |command: &str| json!({"command": command, "escape_sandbox": "Check the sandbox escape policy."});
    let link = assets.join("link");
    for (id, command, target) in [
        // Plain cp preserves the link; the copied-link check sees its target.
        ("copy-preserved-link", "cp -r assets .", &denied_folder),
        // With -L the copy reads the protected descendant of the target.
        ("copy-followed-link", "cp -RL assets .", &linked_folder),
    ] {
        std::os::unix::fs::symlink(target, &link).unwrap();
        let refused = head_bash_reply(&f, &identity, id, arguments(command)).await;
        let response = refused.response_for_test();
        assert_eq!(
            response.data["code"], "path_access_denied",
            "{id}: {response:?}"
        );
        assert!(f.fake.calls("consent.request").is_empty());
        std::fs::remove_file(&link).unwrap();
    }

    // Neither protected path is in the landing tree once the link is gone.
    let arguments = arguments("cp -r assets .");
    let completed = {
        let _route = crate::access_policy::ask_route_guard(Some(
            access_grants::ask_route_for_call(&identity, "bash", &arguments),
        ));
        submit_scoped_bash(&f, &identity, "copy-unrelated-deny", arguments).0
    };
    decline_escape(&f, 0, completed).await;
}

/// A classic head with no shell-permission responder drops the scanner's
/// plain per-command ask before it files the sandbox escape card, so the
/// read-deny check of the trees a recursive command reads still runs. A
/// quoted recursive flag, and links that a recursive copy or reader follows
/// into a read-denied folder, are refused before any card. A literal protected
/// operand is refused even when the flag is unreadable. Without such an
/// operand, the card decides about an unreadable recursive read, as about a
/// list of names that AFT can't read (`-T list`, `-@`, `-x @list`).
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_broca_refuses_quoted_flags_and_followed_links_before_the_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = broca_head(&f);
    let root = &identity.project_root;
    let private = root.join("private");
    let assets = root.join("assets");
    let public = root.join("public");
    for folder in [&private, &assets, &public] {
        std::fs::create_dir(folder).unwrap();
    }
    let denied = private.join("denied.txt");
    std::fs::write(&denied, "fixture denied by policy").unwrap();
    std::fs::write(assets.join("logo.txt"), "asset").unwrap();
    std::os::unix::fs::symlink(&private, assets.join("link")).unwrap();
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.sandbox.read_deny = vec![denied];
    });
    assert!(!f.ctx.config().bash_permissions);

    let arguments = |command: String| json!({"command": command, "escape_sandbox": "Check the sandbox escape policy."});
    let (private, assets, public) = (
        private.display().to_string(),
        assets.display().to_string(),
        public.display().to_string(),
    );
    let archive = format!("{public}/assets.tar");
    for (id, command) in [
        ("quoted-grep", format!("grep '-r' pattern '{private}'")),
        ("quoted-ls", format!("ls \"-R\" '{private}'")),
        ("scp-link", format!("scp -r '{assets}' '{public}'")),
        ("grep-link", format!("grep -R pattern '{assets}'")),
        ("cp-link", format!("cp -RL '{assets}' '{public}'")),
        ("tar-link", format!("tar -hcf '{archive}' '{assets}'")),
        ("find-link", format!("find -L '{assets}' -name denied.txt")),
        (
            "zip-pattern-walk",
            format!("zip -R '{public}/out.zip' '*.txt'"),
        ),
        (
            "expanded-flag-with-protected-operand",
            format!("grep \"$FLAG\" pattern '{private}'"),
        ),
        (
            "unknown-option-with-protected-operand",
            format!("grep --frobnicate -r pattern '{private}'"),
        ),
    ] {
        let refused = head_bash_reply(&f, &identity, id, arguments(command)).await;
        let response = refused.response_for_test();
        assert_eq!(
            response.data["code"], "path_access_denied",
            "{id}: {response:?}"
        );
    }
    for (id, command) in [
        (
            "expanded-flag",
            format!("grep \"$FLAG\" pattern '{public}'"),
        ),
        (
            "unknown-option",
            format!("grep --frobnicate -r pattern '{public}'"),
        ),
        ("files-from", format!("tar -T list -cf '{archive}'")),
        // zip reads the names to archive from standard input, or its
        // exclude patterns from a file.
        ("zip-names-stdin", format!("zip -r -@ '{public}/out.zip'")),
        (
            "zip-pattern-file",
            format!("zip -r '{public}/out.zip' '{public}' -x @list"),
        ),
    ] {
        let response = escape_preflight_reply(&f, true, arguments(command));
        assert_eq!(
            response.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
            "{id}: {response:?}"
        );
    }
    assert!(f.fake.calls("consent.request").is_empty());

    // A recursive read that doesn't follow the link still reaches the card.
    let arguments = arguments(format!("grep -r pattern '{assets}'"));
    let completed = {
        let _route = crate::access_policy::ask_route_guard(Some(
            access_grants::ask_route_for_call(&identity, "bash", &arguments),
        ));
        submit_scoped_bash(&f, &identity, "unfollowed-link", arguments).0
    };
    decline_escape(&f, 0, completed).await;

    // Neither `R` nor `@` in zip's output filename is a flag. A file named
    // like an option after `--` doesn't enable an option either.
    for (index, (id, command)) in [
        (
            "zip-output-value",
            format!("zip -O'{public}/Release@2.zip' '{public}/existing.zip' '{assets}/logo.txt'"),
        ),
        (
            "zip-after-dashes",
            format!("zip '{public}/out.zip' -- --names-stdin"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let arguments =
            json!({"command": command, "escape_sandbox": "Check the sandbox escape policy."});
        let completed = {
            let _route = crate::access_policy::ask_route_guard(Some(
                access_grants::ask_route_for_call(&identity, "bash", &arguments),
            ));
            submit_scoped_bash(&f, &identity, id, arguments).0
        };
        decline_escape(&f, index + 1, completed).await;
    }
    assert!(Path::new(&public).read_dir().unwrap().next().is_none());
}

/// On a classic head with no shell-permission responder, an option value
/// decides whether a command walks a read-denied folder: a value `tar
/// --exclude` takes from the next word is never read as `--no-recursion`,
/// and a `grep -d` value the scanner can't read may be `recurse`. A literal
/// protected operand is refused regardless of how the option is parsed.
/// Unknown options with ordinary operands reach the card.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_broca_reads_option_values_before_the_card() {
    use aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE;
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = broca_head(&f);
    let root = &identity.project_root;
    let private = root.join("private");
    let assets = root.join("assets");
    let public = root.join("public");
    let ordinary = root.join("ordinary");
    for folder in [&private, &assets, &public, &ordinary] {
        std::fs::create_dir(folder).unwrap();
    }
    let denied = private.join("denied.txt");
    std::fs::write(&denied, "fixture denied by policy").unwrap();
    std::os::unix::fs::symlink(&private, assets.join("link")).unwrap();
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.sandbox.read_deny = vec![denied];
    });
    assert!(!f.ctx.config().bash_permissions);

    let arguments = |command: String| json!({"command": command, "escape_sandbox": "Check the sandbox escape policy."});
    let (private, assets, public) = (
        private.display().to_string(),
        assets.display().to_string(),
        public.display().to_string(),
    );
    let archive = format!("{public}/private.tar");
    let unclear_options = |path: &str| {
        [
            (
                "grep-directories-value",
                format!("grep -d \"${{MODE:-recurse}}\" pattern '{path}'"),
            ),
            (
                "tar-either-reading",
                format!("tar -c -L --no-recursion -f '{archive}' '{path}'"),
            ),
            (
                "tar-exclude-from-value",
                format!("tar -c -X --no-recursion -f '{archive}' '{path}'"),
            ),
        ]
    };
    for (id, command) in [
        (
            "tar-exclude-value",
            format!("tar -cf '{archive}' --exclude --no-recursion '{private}'"),
        ),
        ("bsd-grep-link", format!("grep -rS pattern '{assets}'")),
        ("cp-hard-links", format!("cp -rl '{assets}' '{public}'")),
    ]
    .into_iter()
    .chain(unclear_options(&private))
    {
        let refused = head_bash_reply(&f, &identity, id, arguments(command)).await;
        let response = refused.response_for_test();
        assert_eq!(
            response.data["code"], "path_access_denied",
            "{id}: {response:?}"
        );
    }
    for (id, command) in unclear_options(ordinary.to_str().unwrap()) {
        let response = escape_preflight_reply(&f, true, arguments(command));
        assert_eq!(response.data["code"], REQUIRED_CODE, "{id}: {response:?}");
    }
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(Path::new(&public).read_dir().unwrap().next().is_none());
}

/// Every head's sandbox escape keeps the shell scanner, whether or not its
/// route can answer shell questions, with the sandbox not strict and
/// `bash_permissions` off. `outside_project: refuse` refuses a named write
/// outside the project before any escape card is filed. Under `ask`, a head
/// whose host answers folder questions is asked before the card, and for a
/// head without one the card itself is the question.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_outside_write_is_refused_asked_or_carded_for_every_head() {
    use crate::config::OutsideProject;

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Credentials);
    assert!(!f.ctx.config().bash_permissions);
    let outside = f.dir.path().join("outside-escape-write.txt");
    let command = format!("printf x > '{}'", outside.display());
    let arguments = json!({"command": command, "escape_sandbox": "Write outside the project."});
    for (name, identity) in [("direct", head_with_host(&f)), ("broca", broca_head(&f))] {
        f.ctx
            .update_config(|cfg| cfg.file_access.outside_project = OutsideProject::Refuse);
        let refused = head_bash_reply(
            &f,
            &identity,
            &format!("{name}-outside-refuse"),
            arguments.clone(),
        )
        .await;
        let response = refused.response_for_test();
        assert_eq!(
            response.data["code"], "path_outside_root",
            "{name}: {response:?}"
        );

        f.ctx
            .update_config(|cfg| cfg.file_access.outside_project = OutsideProject::Ask);
        if name == "broca" {
            assert!(f.fake.calls("consent.request").is_empty());
            let completed = {
                let _route = crate::access_policy::ask_route_guard(Some(
                    access_grants::ask_route_for_call(&identity, "bash", &arguments),
                ));
                submit_scoped_bash(&f, &identity, "broca-outside-ask", arguments.clone()).0
            };
            decline_escape(&f, 0, completed).await;
            continue;
        }
        let asked = head_bash_reply(
            &f,
            &identity,
            &format!("{name}-outside-ask"),
            arguments.clone(),
        )
        .await;
        let response = asked.response_for_test();
        assert_eq!(
            response.data["code"],
            crate::protocol::ERROR_PERMISSION_REQUIRED,
            "{name}: {response:?}"
        );
        let asks: Vec<crate::bash_permissions::PermissionAsk> =
            serde_json::from_value(response.data["asks"].clone()).unwrap();
        // The redirect target's folder is the outside directory being asked about.
        let outside_dir = f.dir.path().file_name().unwrap().to_string_lossy();
        assert!(
            asks.iter().any(|ask| {
                ask.kind == crate::bash_permissions::PermissionKind::ExternalDirectory
                    && (ask
                        .patterns
                        .iter()
                        .any(|p| p.contains(outside_dir.as_ref()))
                        || ask
                            .targets
                            .iter()
                            .any(|t| t.path.ends_with("outside-escape-write.txt")))
            }),
            "{name}: {asks:?}"
        );
    }
    assert_eq!(f.fake.calls("consent.request").len(), 1);
    assert!(!outside.exists());
}

/// An ordinary call does not go through the escape preflight, so the server
/// does not turn the shell scanner on for it. With the sandbox not strict and
/// `bash_permissions` off, a write outside the project reaches the native
/// launch plan with no outside-project ask or refusal, on either kind of head.
/// This pins today's ordinary behavior; the escape test above covers the
/// scanner on the escape path.
#[cfg(unix)]
#[tokio::test]
async fn ordinary_head_bash_outside_write_is_not_scanned_outside_strict() {
    use crate::config::OutsideProject;
    use aft_engine::sandbox_spawn::{
        clear_sandbox_spawn_test_seam, install_sandbox_spawn_test_seam,
        sandbox_spawn_test_observations, RequestedSandboxTier,
    };

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let root = f.ctx.config().project_root.clone().unwrap();
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Credentials);
    assert!(!f.ctx.config().bash_permissions);
    let outside = f.dir.path().join("outside-ordinary-write.txt");
    let arguments = json!({"command": format!("printf x > '{}'", outside.display()), "wait": true});
    install_sandbox_spawn_test_seam(root.clone());
    for (name, identity) in [("direct", head_with_host(&f)), ("broca", broca_head(&f))] {
        for policy in [OutsideProject::Refuse, OutsideProject::Ask] {
            f.ctx
                .update_config(|cfg| cfg.file_access.outside_project = policy);
            let before = sandbox_spawn_test_observations(&root).len();
            let done = head_bash_reply(
                &f,
                &identity,
                &format!("{name}-ordinary-{policy:?}"),
                arguments.clone(),
            )
            .await;
            let response = done.response_for_test();
            assert_ne!(
                response.data["code"], "path_outside_root",
                "{name} {policy:?}: {response:?}"
            );
            assert_ne!(
                response.data["code"],
                crate::protocol::ERROR_PERMISSION_REQUIRED,
                "{name} {policy:?}: {response:?}"
            );
            let launched = sandbox_spawn_test_observations(&root);
            assert_eq!(
                launched.len(),
                before + 1,
                "{name} {policy:?}: {response:?}"
            );
            assert_eq!(
                launched[before].requested_tier,
                RequestedSandboxTier::Native
            );
        }
    }
    clear_sandbox_spawn_test_seam(&root);
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(unix)]
fn publish_escape_setting(f: &Fixture, setting: SandboxEscape) {
    let before = f.ctx.config_unpinned();
    let mut candidate = (*before).clone();
    candidate.sandbox.escape = setting;
    let applied = crate::config_live::apply_live_config(&before, &candidate, &before);
    assert_eq!(
        applied.applied.contains(&"sandbox.escape"),
        before.sandbox.escape != setting
    );
    f.ctx.set_config(applied.next);
}

#[cfg(unix)]
async fn escape_reply(
    mut completed: mpsc::Receiver<bash::BashDeferredCompletion>,
) -> bash::BashDeferredCompletion {
    tokio::time::timeout(Duration::from_secs(10), completed.recv())
        .await
        .expect("sandbox escape settled")
        .expect("sandbox escape reply")
}

#[cfg(unix)]
async fn decline_escape(
    f: &Fixture,
    index: usize,
    mut completed: mpsc::Receiver<bash::BashDeferredCompletion>,
) {
    let card = tokio::select! {
        card = wait_for_request_at(&f.fake, index) => card,
        done = completed.recv() => panic!("expected a card, got {:?}", done.as_ref().map(|done| done.response_for_test())),
    };
    assert_eq!(card["kind"], "sandbox_escape");
    f.fake.answer(
        card["sandbox_escape"]["call_key"].as_str().unwrap(),
        answer(&card, "answered", Some("decline")),
    );
    assert_eq!(
        escape_reply(completed).await.response_for_test().data["code"],
        "sandbox_escape_declined"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_setting_is_live_and_project_harness_cannot_skip_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let project = crate::config_resolve::ConfigTier {
        tier: "project".into(),
        source: identity.project_root.join("aft.jsonc").display().to_string(),
        doc: r#"{"harnesses":{"opencode":{"sandbox":{"escape":"allow","profile":{"head":"strict"}}}}}"#.into(),
    };
    let resolved = crate::config_resolve::resolve_config_for_harness(
        &[project],
        Some(&crate::harness::Harness::Opencode),
    );
    assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
    f.ctx
        .update_config(|config| config.sandbox = resolved.config.sandbox);
    let arguments = json!({
        "command":"printf escaped", "escape_sandbox":"Run a sandbox escape to print a fixture.",
        "permissions_granted":["printf escaped"],
    });

    let (completed, _touched) =
        submit_scoped_bash(&f, &identity, "project-harness-ask", arguments.clone());
    decline_escape(&f, 0, completed).await;

    publish_escape_setting(&f, SandboxEscape::Allow);
    let (completed, _touched) = submit_scoped_bash(&f, &identity, "live-allow", arguments.clone());
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["exit_code"], 0);
    assert_eq!(f.fake.calls("consent.request").len(), 1);
    assert!(f.fake.calls("consent.report_execution").is_empty());
    let db = f.ctx.db().unwrap();
    let decision: (String, Option<String>, String) = db.lock().unwrap().query_row(
        "SELECT decision, elicitation_id, escapes_level FROM sandbox_escape_records WHERE decision='allowed_by_setting'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(
        decision,
        ("allowed_by_setting".into(), None, "strict".into())
    );

    publish_escape_setting(&f, SandboxEscape::Ask);
    let (completed, _touched) = submit_scoped_bash(&f, &identity, "live-ask", arguments);
    decline_escape(&f, 1, completed).await;
}

/// A main agent under CortexKit has a level also when nobody wrote one down.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_allow_works_with_the_level_that_nobody_wrote_down() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head_with_host(&f);
    // Only a session under the service gets the default level.
    f.ctx
        .app()
        .set_subc_connection_file(f.ctx.storage_dir().join("connection.json"));
    let sandbox = f.ctx.config_unpinned().sandbox.clone();
    assert!(!sandbox.profile_explicit.head && sandbox.profile.head == SandboxMode::Off);
    publish_escape_setting(&f, SandboxEscape::Allow);
    let arguments = json!({
        "command": "printf escaped",
        "escape_sandbox": "Print a fixture.",
        "permissions_granted": ["printf escaped"],
    });
    let (completed, _touched) = submit_scoped_bash(&f, &identity, "implicit-allow", arguments);
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    assert!(f.fake.calls("consent.request").is_empty());
    let level: String = f
        .ctx
        .db()
        .unwrap()
        .lock()
        .unwrap()
        .query_row(
            "SELECT escapes_level FROM sandbox_escape_records WHERE decision='allowed_by_setting'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(level, "credentials");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_allow_keeps_shell_scanner_and_launches_once() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    publish_escape_setting(&f, SandboxEscape::Allow);
    let identity = head_with_host(&f);
    let marker = identity.project_root.join("scanner-marker");
    let mut arguments = json!({
        "command": format!("printf x >> {}", marker.display()),
        "escape_sandbox": "Write the fixture marker.",
        "permissions_requested": true,
    });
    let (completed, _touched) =
        submit_scoped_bash(&f, &identity, "scanner-first", arguments.clone());
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    assert_eq!(
        response.data["code"],
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "{response:?}"
    );
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(!marker.exists());

    let asks = serde_json::from_value::<Vec<crate::bash_permissions::PermissionAsk>>(
        response.data["asks"].clone(),
    )
    .unwrap();
    arguments["permissions_granted"] = json!(bash::permission_grants_for_retry(&asks));
    let (completed, _touched) = submit_scoped_bash(&f, &identity, "scanner-approved", arguments);
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "x");
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_allow_does_not_authorize_an_ordinary_shell() {
    use aft_engine::sandbox_spawn::{
        clear_sandbox_spawn_test_seam, install_sandbox_spawn_test_seam, native_sandbox_enforced,
        sandbox_spawn_test_observations, RequestedSandboxTier,
    };

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    publish_escape_setting(&f, SandboxEscape::Allow);
    let identity = head(&f);
    assert!(native_sandbox_enforced(
        f.ctx.as_ref(),
        &identity.spawn_principal
    ));
    let launcher = f.dir.path().join("profile-capture");
    let profile = f.dir.path().join("ordinary-profile.json");
    // The Rust test binary cannot re-exec as an AFT sandbox launcher. Capture
    // the real resolved profile before running the fixture command.
    crate::executable_cache::write_executable(&launcher, format!(
        "#!/bin/sh\nshift\n[ \"$1\" = --profile-json ] || exit 91\nprintf '%s' \"$2\" > '{}'\nshift 2\nwhile [ \"$#\" -gt 0 ] && [ \"$1\" != -- ]; do shift; done\n[ \"$#\" -gt 0 ] || exit 92\nshift\nexec \"$@\"\n", profile.display()
    ).as_bytes()).unwrap();
    let _launcher =
        aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test(
            &identity.project_root,
            launcher,
        );
    install_sandbox_spawn_test_seam(identity.project_root.clone());
    let (completed, _touched) = submit_scoped_bash(
        &f,
        &identity,
        "ordinary-allow",
        json!({"command":"printf ordinary"}),
    );
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    let observations = sandbox_spawn_test_observations(&identity.project_root);
    clear_sandbox_spawn_test_seam(&identity.project_root);
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["exit_code"], 0);
    let profile: Value = serde_json::from_slice(&std::fs::read(profile).unwrap()).unwrap();
    assert_eq!(profile["mode"], "strict");
    assert!(!observations.is_empty());
    assert!(observations
        .iter()
        .all(|observation| observation.requested_tier == RequestedSandboxTier::Native));
    assert!(f.fake.calls("consent.request").is_empty());
    let count: i64 = f
        .ctx
        .db()
        .unwrap()
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM sandbox_escape_records", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_allow_denies_a_strict_principal_without_a_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    publish_escape_setting(&f, SandboxEscape::Allow);
    let mut identity = head(&f);
    let data = Arc::get_mut(&mut identity.0).unwrap();
    let AuthenticatedPrincipal::RouteBind { harness, .. } = &mut data.spawn_principal else {
        panic!("expected a route principal");
    };
    *harness = "mcp:strict-fixture".into();
    assert!(crate::sandbox_spawn::principal_requires_strict(
        &identity.spawn_principal
    ));
    let (completed, _touched) = submit_scoped_bash(
        &f,
        &identity,
        "strict-allow",
        json!({
            "command":"printf strict", "escape_sandbox":"Print the fixture with a strict principal.",
            "permissions_granted":["printf strict"],
        }),
    );
    assert_eq!(
        escape_reply(completed).await.response_for_test().data["code"],
        "sandbox_escalation_denied"
    );
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_allow_cannot_approve_for_an_ended_head_scope() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    publish_escape_setting(&f, SandboxEscape::Allow);
    let identity = head(&f);
    let db = f.ctx.db().unwrap();
    crate::db::access_grants::end_scope_grants(
        &db.lock().unwrap(),
        &access_grants::scope_key(&identity),
    )
    .unwrap();
    let (completed, _touched) = submit_scoped_bash(
        &f,
        &identity,
        "ended-head",
        json!({
            "command":"printf ended", "escape_sandbox":"The caller scope already ended.",
            "permissions_granted":["printf ended"],
        }),
    );
    assert_eq!(
        escape_reply(completed).await.response_for_test().data["code"],
        "sandbox_escape_unavailable"
    );
    assert!(f.fake.calls("consent.request").is_empty());
    let count: i64 = db
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM sandbox_escape_records", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_allow_does_not_change_an_untrusted_bind_result() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    publish_escape_setting(&f, SandboxEscape::Allow);
    let identity = head(&f);
    let _identity =
        aft_subc::testing::secret_consent::SecretIdentityGuard::install(identity.clone());
    let request = bash_request(
        &identity,
        "untrusted-bind",
        json!({
            "command":"printf untrusted", "escape_sandbox":"Print the fixture as an untrusted bind.",
        }),
    );
    // Even if an identity is accidentally stamped as a head, the actual
    // dispatch bind must separately be first-party for an automatic approval.
    let response = escape::dispatch_with_setting(
        |request, ctx| crate::commands::bash::handle(&request, ctx),
        request,
        &f.ctx,
        &BindTrust::Untrusted,
        || true,
    );
    assert_eq!(
        response.data["code"],
        aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE
    );
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(unix)]
static AUTO_APPROVED_REQUEST: StdMutex<Option<RawRequest>> = StdMutex::new(None);

#[cfg(unix)]
fn dispatch_short_escape(request: RawRequest, ctx: &AppContext) -> Response {
    let approved = request.params["permissions_granted"]
        .as_array()
        .is_some_and(|grants| {
            grants
                .iter()
                .any(|grant| grant.as_str().is_some_and(|id| id.starts_with("esc_")))
        });
    if approved {
        assert!(AUTO_APPROVED_REQUEST
            .lock()
            .unwrap()
            .replace(request.clone())
            .is_none());
    }
    let response = crate::commands::bash::handle(&request, ctx);
    if let Some(task_id) = response.data["task_id"].as_str().filter(|_| approved) {
        let db = ctx.db().unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        // Wait inside the dispatch so the terminal task row is saved before
        // the escape audit can attach the task ID from the launch response.
        loop {
            let finished: bool = db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM bash_tasks WHERE task_id=?1 AND exit_code=7)",
                    [task_id],
                    |row| row.get(0),
                )
                .unwrap();
            if finished {
                break;
            }
            assert!(
                Instant::now() < end,
                "short escape task did not persist its terminal state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    response
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_allow_audits_a_finished_background_task_and_consumes_the_grant() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Strict;
        config.experimental_bash_background = true;
    });
    f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());
    publish_escape_setting(&f, SandboxEscape::Allow);
    let identity = head(&f);
    let (completed, _touched) = submit_head_dispatch(
        &f,
        &identity,
        "short-background",
        json!({
            "command":"exit 7", "escape_sandbox":"Run a short background fixture.", "background":true,
            "permissions_granted":["exit 7"],
        }),
        None,
        dispatch_short_escape,
    );
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    let task_id = response.data["task_id"].as_str().unwrap();
    let db = f.ctx.db().unwrap();
    let audit: (Option<String>, String, i64) = db.lock().unwrap().query_row(
        "SELECT elicitation_id, exit_status, exit_code FROM sandbox_escape_records WHERE decision='allowed_by_setting' AND task_id=?1",
        [task_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(audit, (None, "failed".into(), 7));
    assert!(f.fake.calls("consent.request").is_empty());

    let approved = AUTO_APPROVED_REQUEST.lock().unwrap().take().unwrap();
    // A replayed request arrives through the same route, which the server marks
    // as having nobody to answer shell questions when its replies are model-only.
    let replay = crate::bash_permissions::with_no_shell_permission_responder(
        escape::model_only_reply(&identity),
        || actual_bash(approved, &identity, &f.ctx),
    );
    assert!(!replay.success, "{replay:?}");
    assert_eq!(replay.data["code"], "sandbox_escalation_denied");
    assert_eq!(replay.data["mismatch_class"], "consumed", "{replay:?}");
}

/// The open card is saved in aft.db, but the one-shot host grant it was filed
/// with lives only in the memory of the AFT process that minted it. After a
/// restart the agent retries the same call while the person's card is still
/// pending, and the retry mints a fresh grant. When the person approves the
/// saved card, the command must run exactly once with the fresh grant, without
/// a second card. Neither the dead process's grant nor the used fresh grant may
/// run the command again afterwards.
#[tokio::test]
async fn sandbox_escape_card_approved_after_a_restart_runs_with_the_retry_grant() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    let identity = head(&f);
    let marker = identity.project_root.join("restart-escape-marker");
    let mut arguments = json!({
        "command": format!("printf x >> '{}'", marker.display()),
        "escape_sandbox": "Write the marker with the person's login.",
        "permissions_requested": true,
    });
    // The head's host answers the shell scanner's own asks before the card.
    let mut first = actual_bash(
        bash_request(&identity, "restart-escape", arguments.clone()),
        &identity,
        &f.ctx,
    );
    if first.data["code"] == aft_base::protocol::ERROR_PERMISSION_REQUIRED {
        let asks: Vec<aft_engine::bash_permissions::PermissionAsk> =
            serde_json::from_value(first.data["asks"].clone()).unwrap();
        arguments["permissions_granted"] = json!(bash::permission_grants_for_retry(&asks));
        first = actual_bash(
            bash_request(&identity, "restart-escape-scanned", arguments.clone()),
            &identity,
            &f.ctx,
        );
    }
    assert_eq!(
        first.data["code"],
        aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
        "{first:?}"
    );
    let fresh = escape::requested_permission(&first).unwrap();
    let Permission::SandboxEscape {
        permissions: fresh_grants,
        ..
    } = &fresh
    else {
        unreachable!("the plan converts to an escape permission")
    };
    let fresh_grant = fresh_grants[0].clone();
    let stale_grant = "esc_minted_before_restart";
    assert_ne!(fresh_grant, stale_grant);

    // The card the earlier process saved for the same call. Its grant id was
    // never minted in this process, exactly as after a restart.
    let mut before_restart = fresh.clone();
    if let Permission::SandboxEscape { permissions, .. } = &mut before_restart {
        *permissions = vec![stale_grant.into()];
    }
    let saved_call_key = {
        let db = f.ctx.db().unwrap();
        let Prep::Ask(prep) = escape::prepare(
            &db,
            &identity,
            "bash",
            &arguments,
            &before_restart,
            None,
            false,
            None,
            false,
            false,
        )
        .unwrap() else {
            panic!("the saved card was not opened");
        };
        prep.call_key
    };

    let scanner_grants: Vec<String> = arguments["permissions_granted"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let reruns = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&reruns);
    let call = held_call(&f, &identity, arguments.clone());
    let rerun_identity = identity.clone();
    let ctx = f.ctx.clone();
    let rerun_arguments = arguments.clone();
    let rerun_scanner_grants = scanner_grants.clone();
    let running = tokio::spawn(async move {
        run_with_consent(call, (first, String::new()), move |_route, grants| {
            seen.lock().unwrap().push(grants.clone());
            let mut params = rerun_arguments.clone();
            let mut presented = grants;
            presented.extend(rerun_scanner_grants.iter().cloned());
            params["permissions_granted"] = json!(presented);
            let response = actual_bash(
                bash_request(&rerun_identity, "restart-escape-rerun", params),
                &rerun_identity,
                &ctx,
            );
            async move { Some((response, String::new())) }
        })
        .await
    });
    let card = wait_for_request(&f.fake).await;
    assert_eq!(card["sandbox_escape"]["call_key"], saved_call_key);
    f.fake
        .answer(&saved_call_key, answer(&card, "answered", Some("run_once")));
    let response = tokio::time::timeout(Duration::from_secs(30), running)
        .await
        .expect("approved escape settled")
        .unwrap()
        .expect("approved escape reply")
        .0;
    // Calling the bash handler directly only starts the task. Wait for the
    // shell to exit before reading the marker.
    #[cfg(unix)]
    {
        assert!(response.success, "{response:?}");
        let terminal = wait_task(&f, &identity, &response).await;
        assert_eq!(terminal.exit_code, Some(0), "{terminal:?}");
    }
    // On Windows AFT starts its own program, which starts the shell. Here that
    // program is this test's, so the launch is proven but not the command. It
    // ends at once, because it doesn't know the argument, and that can happen
    // before AFT has handed it the command.
    #[cfg(windows)]
    {
        if response.success {
            let terminal = wait_task(&f, &identity, &response).await;
            assert!(
                terminal.output_preview.contains("host-stdin"),
                "{terminal:?}"
            );
        } else {
            assert_eq!(
                response.data["message"],
                aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE,
                "{response:?}"
            );
        }
        assert!(!marker.exists());
        std::fs::write(&marker, "x").unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&marker)
            .as_deref()
            .map_err(std::io::Error::kind),
        Ok("x"),
        "approved escape did not append to {}: {response:?}",
        marker.display()
    );
    assert_eq!(*reruns.lock().unwrap(), [vec![fresh_grant.clone()]]);
    assert_eq!(f.fake.calls("consent.request").len(), 1);

    for (id, grant) in [("stale", stale_grant), ("used", fresh_grant.as_str())] {
        let mut params = arguments.clone();
        let mut presented = vec![grant.to_owned()];
        presented.extend(scanner_grants.iter().cloned());
        params["permissions_granted"] = json!(presented);
        let response = actual_bash(
            bash_request(&identity, &format!("restart-escape-{id}"), params),
            &identity,
            &f.ctx,
        );
        assert_eq!(
            response.data["code"], "sandbox_escalation_denied",
            "the {id} grant was not refused at launch: {response:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "x",
            "the {id} grant ran the command again: {response:?}"
        );
    }
}

#[tokio::test]
async fn sandbox_escape_run_once_executes_once_and_reports_without_output() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (response, fake, f) = outcome_case("answered", Some("run_once")).await;
    let response = response.unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("marker-answered")).unwrap(),
        "x"
    );
    let requests = fake.calls("consent.request");
    assert_eq!(requests.len(), 1);
    let fields = &requests[0]["sandbox_escape"];
    assert_eq!(fields["expires_in_ms"], 600_000);
    assert_eq!(fields["escapes_level"], "strict");
    assert_eq!(fields["shell"], TEST_SHELL);
    assert_eq!(
        fields["cwd"],
        json!(f.ctx.config().project_root.as_ref().unwrap())
    );
    let reports = execution::wait_for_report(&fake).await;
    assert_eq!(
        reports,
        [json!({"elicitation_id":"el_1", "execution":"executed"})]
    );
    let call_key = requests[0]["sandbox_escape"]["call_key"].as_str().unwrap();
    let db = f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let row = records::get(&conn, call_key).unwrap().unwrap();
    assert_eq!(row.agent_id.as_deref(), Some("agent-escape"));
    assert_eq!(row.decision, "run_once");
    assert_eq!(row.exit_status.as_deref(), Some("completed"));
    assert_eq!(row.exit_code, Some(0));
    let columns = conn
        .prepare("PRAGMA table_info(sandbox_escape_records)")
        .unwrap()
        .query_map([], |column| column.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(!columns.iter().any(|name| name.contains("output")));
}

#[tokio::test(start_paused = true)]
async fn consent_restart_escape_run_once_executes_once_on_the_same_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (response, fake, f) = flow(FlowOptions {
        interrupted: true,
        ..Default::default()
    })
    .await;
    let response = response.unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("marker-answered")).unwrap(),
        "x"
    );
    assert_retried_card(&fake, "el_1");
}

#[tokio::test(start_paused = true)]
async fn consent_restart_escape_cancel_during_retry_withdraws() {
    stop_in_backoff(false).await;
}

#[tokio::test(start_paused = true)]
async fn consent_restart_escape_deadline_during_retry_expires_and_withdraws() {
    stop_in_backoff(true).await;
}

async fn stop_in_backoff(expire: bool) {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    interrupt_awaits(&f.fake);
    let root = f.ctx.config().project_root.clone().unwrap();
    let (first, arguments) = request_plan("escape-interrupted", "true", &root);
    let mut call = held_call(&f, &head(&f), arguments);
    let route = call.route;
    let deadline = expire.then(|| Instant::now() + Duration::from_millis(250));
    if let Some(deadline) = deadline {
        call.reply_deadline = deadline + RERUN_MARGIN;
    }
    let mut call = tokio::spawn(run_with_consent(
        call,
        (first, String::new()),
        |_, _| async { panic!("a stopped call cannot run") },
    ));
    tokio::select! {
        _ = async {
            while f.fake.calls("consent.await").is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        } => {}
        result = &mut call => panic!("call ended at the transport break: {result:?}"),
    }
    assert_eq!(f.fake.calls("consent.await").len(), 1);
    if let Some(deadline) = deadline {
        let remaining = tokio::time::Instant::from_std(deadline)
            .saturating_duration_since(tokio::time::Instant::now());
        tokio::time::advance(remaining + Duration::from_millis(1)).await;
    } else {
        note_route_closed(route);
    }
    // The test clock controls the pause, not the database work after withdrawal.
    tokio::time::resume();
    let result = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap();
    if expire {
        let response = result.unwrap().0;
        assert_eq!(
            response.data["message"],
            aft_engine::sandbox_spawn::sandbox_escape::EXPIRED
        );
    } else {
        assert!(result.is_none(), "{result:?}");
    }
    assert_eq!(
        f.fake.calls("consent.withdraw"),
        [json!({"elicitation_id":"el_1"})]
    );
    assert_eq!(f.fake.calls("consent.await").len(), 1);
}

#[tokio::test]
async fn sandbox_escape_approved_dispatch_outcomes_use_execution_report_contract() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (missing_cwd, reason) in [(false, "refused_at_dispatch"), (true, "target_gone")] {
        let (response, fake, _f) = flow(FlowOptions {
            behavior: Behavior::Refuse,
            missing_cwd,
            ..Default::default()
        })
        .await;
        assert!(!response.unwrap().success);
        assert_eq!(
            execution::wait_for_report(&fake).await,
            [
                json!({"elicitation_id":"el_1", "execution":"approved_not_executed", "reason":reason})
            ]
        );
    }

    let (response, fake, _f) = flow(FlowOptions {
        behavior: Behavior::Unknown,
        ..Default::default()
    })
    .await;
    assert!(response.is_none());
    assert_eq!(
        execution::wait_for_report(&fake).await,
        [json!({"elicitation_id":"el_1", "execution":"outcome_unknown"})]
    );

    #[cfg(unix)]
    {
        let (response, fake, _f) = flow(FlowOptions {
            behavior: Behavior::Refuse,
            end_program: true,
            ..Default::default()
        })
        .await;
        assert!(!response.unwrap().success);
        assert_eq!(
            execution::wait_for_report(&fake).await,
            [
                json!({"elicitation_id":"el_1", "execution":"approved_not_executed", "reason":"session_ended"})
            ]
        );
    }
}

#[tokio::test]
async fn sandbox_escape_pruned_execution_report_is_not_retried() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (response, fake, _f) = flow(FlowOptions {
        refuse_report: true,
        ..Default::default()
    })
    .await;
    assert!(response.unwrap().success);
    assert_eq!(execution::wait_for_report(&fake).await.len(), 1);
}

#[tokio::test]
async fn sandbox_escape_without_a_channel_runs_nothing() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    install_test_transport(None);
    let root = f.ctx.config().project_root.clone().unwrap();
    let (first, arguments) = request_plan("escape-no-channel", "printf never", &root);
    let call = held_call(&f, &head(&f), arguments);
    let response = run_with_consent(call, (first, String::new()), |_route, _grants| async {
        None
    })
    .await
    .unwrap()
    .0;
    assert_eq!(
        response.data["code"],
        aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE_CODE
    );
    assert_eq!(
        response.data["message"],
        aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE
    );
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(f.fake.calls("consent.report_execution").is_empty());
    let db = f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let decision: String = conn
        .query_row("SELECT decision FROM sandbox_escape_records", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(decision, "unavailable");
}

#[tokio::test]
async fn sandbox_escape_decline_and_expiry_run_nothing_and_send_no_report() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (state, choice, code, message) in [
        (
            "answered",
            Some("decline"),
            aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE,
            aft_engine::sandbox_spawn::sandbox_escape::DECLINED,
        ),
        (
            "expired",
            None,
            aft_engine::sandbox_spawn::sandbox_escape::EXPIRED_CODE,
            aft_engine::sandbox_spawn::sandbox_escape::EXPIRED,
        ),
        (
            "withdrawn",
            None,
            aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN_CODE,
            aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN,
        ),
    ] {
        let (response, fake, _f) = outcome_case(state, choice).await;
        let response = response.unwrap();
        assert!(!response.success);
        assert_eq!(response.data["code"], code);
        assert_eq!(response.data["message"], message);
        assert!(fake.calls("consent.report_execution").is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_inapplicable_calls_are_refused_before_filing() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    publish_escape_setting(&f, SandboxEscape::Allow);
    let head = head(&f);
    let unstamped = identity(&head.project_root, None);
    let long = "x".repeat(2_001);
    let long_reason = "y".repeat(161);
    let cases = [
        (
            &unstamped,
            json!({"command":"pwd", "escape_sandbox":"worker request"}),
            "Sandbox escape needs the person's approval, but this session can't show an approval card. The command did not run.",
        ),
        (
            &head,
            json!({"command":"pwd", "runon":"linux", "escape_sandbox":"remote request"}),
            aft_engine::sandbox_spawn::sandbox_escape::LOCAL_ONLY,
        ),
        (
            &head,
            json!({"command":long, "escape_sandbox":"long command"}),
            aft_engine::sandbox_spawn::sandbox_escape::COMMAND_INVALID,
        ),
        (
            &head,
            json!({"command":"pwd", "escape_sandbox":"two\nlines"}),
            aft_engine::sandbox_spawn::sandbox_escape::REASON_INVALID,
        ),
        (
            &head,
            json!({"command":"pwd", "escape_sandbox":""}),
            aft_engine::sandbox_spawn::sandbox_escape::REASON_INVALID,
        ),
        (
            &head,
            json!({"command":"pwd", "escape_sandbox":long_reason}),
            aft_engine::sandbox_spawn::sandbox_escape::REASON_INVALID,
        ),
    ];
    for (identity, arguments, message) in cases {
        let response =
            escape::preflight_response(&f.executor, identity, "preflight", &arguments).unwrap();
        assert_eq!(
            response.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::REFUSED_CODE
        );
        assert_eq!(response.data["message"], message);
    }
    assert!(f.fake.calls("consent.request").is_empty());
}

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let sorted = object
                .iter()
                .map(|(key, value)| (key.clone(), canonical(value)))
                .collect::<std::collections::BTreeMap<_, _>>();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn assert_roundtrip<T>(value: &Value)
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let decoded: T = serde_json::from_value(value.clone()).unwrap();
    let encoded = serde_json::to_value(decoded).unwrap();
    assert_eq!(&encoded, value);
    assert_eq!(
        serde_json::to_vec(&canonical(&encoded)).unwrap(),
        serde_json::to_vec(&canonical(value)).unwrap()
    );
}

#[test]
fn sandbox_escape_release_vectors_roundtrip_through_request_and_answer_types() {
    let cases: Value = serde_json::from_str(include_str!(
        "../../../../src/subc/fixtures/sandbox-escape-v1/cases.json"
    ))
    .unwrap();
    let validate = |fields: escape::CardFields| {
        // Keep the shared wire vectors unchanged. The path validator needs
        // native absolute paths, but relative paths must stay relative.
        #[cfg(windows)]
        let fields = {
            let mut fields = fields;
            for path in [&mut fields.cwd, &mut fields.shell] {
                if path.starts_with('/') {
                    *path = format!("C:{}", path.replace('/', "\\"));
                }
            }
            fields
        };
        fields.validate()
    };
    let valid = [
        "file-worker",
        "replay",
        "wrong-filer",
        "missing-agent-stamp",
    ];
    let invalid = [
        "unknown-key",
        "long-command",
        "control-character",
        "text-direction",
        "relative-cwd",
        "long-expiry",
    ];
    let mut requests = 0;
    let mut answers = 0;
    for (name, case) in cases.as_object().unwrap() {
        if case["method"] == "consent.request" {
            requests += 1;
            let params = &case["params"];
            let decoded = serde_json::from_value::<escape::CardRequest>(params.clone());
            if valid.contains(&name.as_str()) {
                let decoded = decoded.unwrap();
                validate(decoded.sandbox_escape).unwrap();
                assert_roundtrip::<escape::CardRequest>(params);
            } else if invalid.contains(&name.as_str()) {
                let invalid_request = match decoded {
                    Err(_) => true,
                    Ok(request) => validate(request.sandbox_escape).is_err(),
                };
                assert!(invalid_request, "{name} must be invalid");
            } else {
                panic!("unreviewed sandbox escape request vector: {name}");
            }
        }
        let result = &case["reply"]["result"];
        let record = if result["kind"] == "sandbox_escape" {
            Some(result)
        } else if result["elicitation"]["kind"] == "sandbox_escape" {
            Some(&result["elicitation"])
        } else {
            None
        };
        if let Some(record) = record {
            answers += 1;
            assert_roundtrip::<escape::AnswerRecord>(record);
        }
    }
    assert_eq!(requests, 10);
    assert_eq!(answers, 7);
}

#[test]
fn sandbox_escape_development_vectors_roundtrip_through_answer_types() {
    let cases: Value = serde_json::from_str(include_str!(
        "../../../../src/subc/fixtures/sandbox-escape-v1/development.json"
    ))
    .unwrap();
    assert_eq!(cases.as_object().unwrap().len(), 2);
    for case in cases.as_object().unwrap().values() {
        let result = &case["reply"]["result"];
        let record = if result["kind"] == "sandbox_escape" {
            result
        } else {
            &result["elicitation"]
        };
        assert_roundtrip::<escape::AnswerRecord>(record);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn card_check_saved_escape_card_keeps_its_outer_require_presence() {
    let (response, _) = request_plan("test", "printf sample", Path::new("/example/project"));
    let permission = escape::requested_permission(&response).unwrap();
    let card = escape::request_params("example", &permission);
    let fields = r#"{"background":false,"call_key":"example","command":"printf sample","cwd":"/example/project","escapes_level":"strict","expires_in_ms":600000,"reason":"Read this file with the person's login.","shell":"/bin/sh"}"#;
    let wire = format!(
        r#"{{"method":"consent.request","params":{{"kind":"sandbox_escape","sandbox_escape":{fields}}}}}"#
    );
    assert_eq!(encode("consent.request", &card).unwrap(), wire.as_bytes());

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let (_, args) = request_plan("test", "printf sample", &identity.project_root);
    let prepare = |grant: &str| {
        let (mut response, _) = request_plan("test", "printf sample", &identity.project_root);
        response.data["sandbox_escape"]["grant_id"] = json!(grant);
        let Prep::Ask(prep) = escape::prepare(
            &f.ctx.db().unwrap(),
            &identity,
            "bash",
            &args,
            &escape::requested_permission(&response).unwrap(),
            None,
            true,
            None,
            false,
            false,
        )
        .unwrap() else {
            panic!("card should file")
        };
        prep
    };
    let filed = prepare("esc_before");
    assert!(filed.request.get("require_presence").is_none());
    demand_check(&f, &filed.key);
    // A process that starts after the update has a new token for the command.
    let retried = prepare("esc_after");
    let mut expected = filed.request.clone();
    expected["require_presence"] = json!(true);
    assert_eq!(retried.request, expected);
    assert!(matches!(
        &retried.grant,
        Permission::SandboxEscape { permissions, .. } if permissions == &["esc_after"]
    ));
}

#[cfg(any(unix, windows))]
fn actual_bash(request: RawRequest, identity: &RouteIdentity, ctx: &AppContext) -> Response {
    let run = || {
        aft_engine::sandbox_spawn::with_authenticated_principal(
            identity.spawn_principal.clone(),
            || {
                aft_engine::sandbox_spawn::with_worker_jail(false, || {
                    aft_tools::commands::bash::handle(&request, ctx)
                })
            },
        )
    };
    // The approval is under test, not whether this computer has the launcher.
    #[cfg(windows)]
    let run = || {
        use aft_engine::sandbox_spawn::windows_mxc::{with_test_support, Support};
        with_test_support(Support::Available, run)
    };
    run()
}

#[cfg(any(unix, windows))]
fn bash_request(identity: &RouteIdentity, id: &str, params: Value) -> RawRequest {
    RawRequest {
        id: id.into(),
        command: "bash".into(),
        lsp_hints: None,
        session_id: Some(identity.session.clone()),
        params,
    }
}

async fn wait_task(
    f: &Fixture,
    identity: &RouteIdentity,
    response: &Response,
) -> aft_engine::bash_background::registry::BgTaskSnapshot {
    let task_id = response.data["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a bash task id: {response:?}"));
    let project = f.ctx.config().project_root.clone();
    let storage = f.ctx.config().storage_dir.clone();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(snapshot) = f.ctx.bash_background().status(
                task_id,
                &identity.session,
                project.as_deref(),
                storage.as_deref(),
                8192,
            ) {
                if snapshot.info.status.is_terminal() {
                    return snapshot;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("bash task did not reach a terminal state: {response:?}"))
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_off_level_runs_normally_without_filing() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Off;
        config.sandbox.profile_explicit.head = true;
    });
    let identity = head(&f);
    let done = head_bash_reply(
        &f,
        &identity,
        "off-escape",
        json!({"command": "printf off-fixture", "wait": true,
               "escape_sandbox": "No sandbox is active."}),
    )
    .await;
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["exit_code"], 0);
    let text = done.text_for_test().unwrap();
    assert!(text.contains("off-fixture"), "{text}");
    assert!(!text.contains("escape_sandbox"), "{text}");
    let remote = escape::preflight_response(
        &f.executor,
        &identity,
        "off-runon",
        &json!({"command":"true", "runon":"linux", "escape_sandbox":"Check the build server."}),
    )
    .expect("runon still cannot be combined with escape_sandbox");
    assert_eq!(
        remote.data["message"],
        aft_engine::sandbox_spawn::sandbox_escape::LOCAL_ONLY
    );
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sandbox_escape_head_cannot_approve_a_named_protected_read() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let root = f.ctx.config().project_root.clone().unwrap();
    let blocked = f.dir.path().join("blocked.txt");
    let marker = root.join("escaped-marker");
    std::fs::write(&blocked, "blocked-fixture").unwrap();
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Strict;
        config.sandbox.read_deny = vec![blocked.clone()];
        config.experimental_bash_background = true;
    });
    f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());

    let denied_marker = root.join("denied-marker");
    let denied = actual_bash(
        bash_request(
            &identity,
            "ordinary-confined-read",
            json!({
                "command": format!("/bin/cat {} > {}", blocked.display(), denied_marker.display()),
                "background": true,
            }),
        ),
        &identity,
        &f.ctx,
    );
    let denied = wait_task(&f, &identity, &denied).await;
    assert_eq!(denied.info.status, aft_base::protocol::BgTaskStatus::Failed);
    assert!(!denied_marker.exists());

    let arguments = json!({
        "command": format!("/bin/cat {} > {}", blocked.display(), marker.display()),
        "escape_sandbox": "Read the blocked fixture once.",
        "background": true,
    });
    let response = actual_bash(
        bash_request(&identity, "protected-escape-read", arguments),
        &identity,
        &f.ctx,
    );
    assert_eq!(response.data["code"], "path_access_denied", "{response:?}");
    assert!(response.data.get("sandbox_escape").is_none());
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(!marker.exists());
}

#[cfg(windows)]
#[test]
fn sandbox_escape_windows_card_accepts_absolute_windows_paths() {
    let mut fields = escape::CardFields {
        call_key: "windows-escape".into(),
        command: "pwd".into(),
        cwd: r"C:\project".into(),
        shell: r"C:\Program Files\PowerShell\7\pwsh.exe".into(),
        escapes_level: SandboxMode::Strict,
        background: false,
        reason: "Windows request".into(),
        expires_in_ms: 10_000,
        partly_read: None,
        command_note: None,
    };
    assert_eq!(fields.validate(), Ok(()));
    for shell in [
        r"C:pwsh.exe",
        r"c:\Windows\pwsh.exe",
        "C:/Windows/pwsh.exe",
        r"\\?\C:\Windows\pwsh.exe",
        r"C:\Windows\..\pwsh.exe",
        "/usr/bin/bash",
    ] {
        fields.shell = shell.into();
        assert_eq!(
            fields.validate(),
            Err("shell must be an absolute path without NUL"),
            "{shell}"
        );
    }
}

/// The folder and the shell reach the card in the agreed spelling however AFT
/// resolved them, and a folder or shell without one files no card.
#[cfg(windows)]
#[tokio::test]
async fn sandbox_escape_windows_card_names_folder_and_shell_in_the_agreed_spelling() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let (_, arguments) = request_plan("spelling", "pwd", &identity.project_root);
    let with = |cwd: &str, shell: &str| {
        let (mut first, _) = request_plan("spelling", "pwd", &identity.project_root);
        first.data["sandbox_escape"]["cwd"] = json!(cwd);
        first.data["sandbox_escape"]["shell"] = json!(shell);
        first
    };
    let bash = r"C:\Program Files\Git\bin\bash.exe";
    for (cwd, shell) in [
        // After this prefix a `.` is a literal name, which has no plain form.
        (r"\\?\c:\Work\.\", bash),
        (r"\\.\C:\Work", bash),
        ("Work", bash),
        (r"C:\Work", "bash.exe"),
        (r"C:\Work", r"C:\Program Files\Git\bin\bash.exe:stream"),
    ] {
        let call = held_call(&f, &identity, arguments.clone());
        let response = run_with_consent(call, (with(cwd, shell), String::new()), |_, _| async {
            panic!("a card without an agreed spelling must not run")
        })
        .await
        .unwrap()
        .0;
        assert_eq!(
            response.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE_CODE,
            "{cwd} {shell}: {response:?}"
        );
    }
    assert!(f.fake.calls("consent.request").is_empty());

    let spelled = with(r"\\?\c:\Work", r"c:/Program Files/Git\bin\bash.exe");
    let permission = escape::requested_permission(&spelled).unwrap();
    let request = escape::request_params("spelling", &permission);
    assert_eq!(request["sandbox_escape"]["cwd"], r"C:\Work");
    assert_eq!(request["sandbox_escape"]["shell"], bash);
}

/// The sample's card without `always_programs`, which AFT offers on Unix only.
#[cfg(windows)]
#[test]
fn sandbox_escape_windows_request_matches_the_sample_of_approvals() {
    let samples: Value = serde_json::from_str(include_str!(
        "../../../../src/subc/fixtures/windows-paths-v1/sandbox-escape.json"
    ))
    .unwrap();
    for app in ["phone", "local_desktop"] {
        let mut wanted = samples[app]["file"]["params"].clone();
        let card = wanted["sandbox_escape"].as_object_mut().unwrap();
        assert!(card.remove("always_programs").is_some());
        let permission = Permission::SandboxEscape {
            command: "make report".into(),
            cwd: r"\\?\c:\Users\zoe\garden".into(),
            permissions: vec!["esc_sample".into()],
            shell: r"c:\Program Files\Git\bin\bash.exe".into(),
            escapes_level: "standard".into(),
            background: false,
            reason: "Build the garden report.".into(),
            partly_read: false,
        };
        let sent = escape::request_params("windows-sandbox", &permission);
        assert_eq!(sent, wanted);
    }
    let mut answered = samples["local_desktop"]["requester_get"]["reply"]["result"].clone();
    // Approvals repeats the card as AFT filed it.
    let card = answered["sandbox_escape"].as_object_mut().unwrap();
    assert!(card.remove("always_programs").is_some());
    assert_eq!(
        escape::decode_record(&answered).unwrap(),
        Settlement::Allow {
            scope: false,
            by_user: true
        }
    );
}

/// An Approvals version that knows no Windows paths refuses the card at once.
#[cfg(windows)]
#[tokio::test]
async fn sandbox_escape_windows_card_refused_by_an_older_approvals_ends_the_call() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.fake.state.lock().unwrap().unix_paths_only = true;
    let root = f.ctx.config().project_root.clone().unwrap();
    let (first, arguments) = request_plan("older", "pwd", &root);
    let call = held_call(&f, &head(&f), arguments);
    let response = tokio::time::timeout(
        Duration::from_secs(30),
        run_with_consent(call, (first, String::new()), |_, _| async {
            panic!("a refused card must not run")
        }),
    )
    .await
    .expect("the refusal ends the held call")
    .unwrap()
    .0;
    assert_eq!(
        response.data["code"],
        aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE_CODE,
        "{response:?}"
    );
    assert_eq!(f.fake.calls("consent.request").len(), 1);
    assert!(f.fake.calls("consent.await").is_empty());
}

#[cfg(windows)]
#[tokio::test]
async fn sandbox_escape_windows_mxc_is_offered_for_an_active_profile() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let head = head(&f);
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Strict);
    let catalog = remote_policy::catalog(json!({}), &head, &f.ctx).unwrap();
    let bash = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "bash")
        .unwrap();
    assert_eq!(
        bash["input_schema"]["properties"]["escape_sandbox"]["type"],
        "string"
    );
    assert!(bash["input_schema"]["properties"].get("sandbox").is_none());
    let response = escape::preflight_response(
        &f.executor,
        &head,
        "windows-escape",
        &json!({"command":"pwd", "escape_sandbox":"Windows request"}),
    );
    assert!(response.is_none(), "{response:?}");
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(windows)]
#[tokio::test]
async fn sandbox_escape_windows_powershell_refuses_a_protected_argument_before_the_card() {
    use aft_engine::{
        bash_background::BashShell,
        bash_permissions,
        sandbox_spawn::{windows_host, windows_mxc},
    };

    if windows_host::resolve_shell(BashShell::Powershell).is_none() {
        eprintln!("skipped: the Windows escape route requires pwsh.exe");
        return;
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let head = head_with_host(&f);
    let dir = head.project_root.join("Private");
    std::fs::create_dir(&dir).unwrap();
    let denied = dir.join("Key.txt");
    let short_option_denied = dir.join("Key");
    let allowed = head.project_root.join("patterns.txt");
    for path in [&denied, &short_option_denied, &allowed] {
        std::fs::write(path, "fixture").unwrap();
    }
    let attached_denied = format!("rg --file='{}' README.md", denied.display());
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.sandbox.read_deny = vec![denied, short_option_denied];
    });
    let preflight = |id, arguments, no_responder| {
        let _route = crate::access_policy::ask_route_guard(Some(
            access_grants::ask_route_for_call(&head, "bash", &arguments),
        ));
        // Verify the approval decision without requiring a launcher installation.
        windows_mxc::with_test_support(windows_mxc::Support::Available, || {
            bash_permissions::with_no_shell_permission_responder(no_responder, || {
                actual_bash(bash_request(&head, id, arguments), &head, &f.ctx)
            })
        })
    };
    let mut mismatches = Vec::new();
    for (command, expected) in [
        (r"& $env:PROGRAM 'private\KEY.txt'", "path_access_denied"),
        (
            r"Get-Content README.md, 'private\KEY.txt'",
            "path_access_denied",
        ),
        ("Get-Content @('README.md', $file)", "permission_required"),
        ("rg -fprivate/key README.md", "path_access_denied"),
        ("rg -ofprivate/key README.md", "path_access_denied"),
        ("rg -fpatterns.txt README.md", "permission_required"),
        ("rg --file patterns.txt README.md", "permission_required"),
        (attached_denied.as_str(), "path_access_denied"),
        ("Get-Content README.md", "permission_required"),
    ] {
        for no_responder in [false, true] {
            let arguments = json!({
                "command": command,
                "shell": "powershell",
                "escape_sandbox": "Check the sandbox escape policy.",
            });
            let reply = preflight(command, arguments, no_responder);
            // Where nobody answers a shell question, the card asks it, too.
            let card = no_responder && expected == "permission_required";
            let expected = if card {
                "sandbox_escape_required"
            } else {
                expected
            };
            if reply.data["code"] != expected || reply.data.get("sandbox_escape").is_some() != card
            {
                mismatches.push(format!(
                    "no_responder={no_responder}, {command}: expected {expected}, got {reply:?}"
                ));
            }
        }
    }
    for permissions in [false, true] {
        f.ctx
            .update_config(|cfg| cfg.bash_permissions = permissions);
        for no_responder in [false, true] {
            for command in [
                r"Get-Content private\KEY.txt # don’t",
                r"head.exe --% private\KEY.txt",
                r"Write-Output input | head.exe --% private\KEY.txt",
                r"& 'head.exe' --% private\KEY.txt",
            ] {
                for granted in [Vec::new(), vec![command]] {
                    let arguments = json!({
                        "command": command,
                        "shell": "powershell",
                        "permissions_requested": permissions,
                        "permissions_granted": granted,
                        "escape_sandbox": "Check the sandbox escape policy.",
                    });
                    let reply = preflight(command, arguments, no_responder);
                    // The protected path is written in plain text, though the
                    // argument reader cannot follow these commands.
                    if reply.data["code"] != "path_access_denied"
                        || reply.data.get("sandbox_escape").is_some()
                    {
                        mismatches.push(format!(
                            "permissions={permissions}, no_responder={no_responder}, granted={granted:?}, {command}: {reply:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));

    for command in [
        "rg --file patterns.txt README.md",
        "rg --file=patterns.txt README.md",
        "curl.exe 'https://example.com/artifact?format=txt'",
    ] {
        let arguments = json!({
            "command": command,
            "shell": "powershell",
            "permissions_granted": [command],
            "escape_sandbox": "Check the sandbox escape policy.",
        });
        let reply = preflight(command, arguments, false);
        assert_eq!(reply.data["code"], "sandbox_escape_required", "{reply:?}");
        assert_eq!(reply.data["sandbox_escape"]["command"], command);
    }
    assert!(f.fake.calls("consent.request").is_empty());
}
