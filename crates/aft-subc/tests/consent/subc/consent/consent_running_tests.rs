fn shell_permission_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    if request.params["permissions_granted"]
        .as_array()
        .is_some_and(|ids| ids.contains(&json!("shell-scanner-fixture")))
    {
        // Only the scanner's permission ask is simulated. The approved
        // retry uses the real shell handler and captures actual output.
        crate::commands::bash::handle(&request, ctx)
    } else {
        Response::error_with_data(
            &request.id,
            crate::protocol::ERROR_PERMISSION_REQUIRED,
            "bash command requires permission",
            json!({"asks":[{
                "kind":"bash", "patterns":["shell-scanner-fixture"], "always":[]
            }]}),
        )
    }
}

#[tokio::test]
async fn program_bash_permission_is_held_until_allowed_and_direct_head_keeps_prompt() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:shell");
    let arguments = json!({"command":"printf codemode-approved"});
    let mut replies = f
        .send_tool(
            &run,
            "bash",
            arguments.clone(),
            9040,
            shell_permission_dispatch,
        )
        .await;
    held(&mut replies).await;
    let request = controlled.request(0).await;
    assert_eq!(request["operation"], "exec");
    assert_eq!(request["command"], "printf codemode-approved");
    assert!(request.get("head_policy").is_none());
    controlled.answer(&request, "allow_scope");
    let result = late(&f, &run, 9040).await;
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("codemode-approved"),
        "{result}"
    );
    assert_ne!(result["isError"], true);
    let mut replies = f
        .send_tool(&f.head, "bash", arguments, 9041, shell_permission_dispatch)
        .await;
    let reply = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        body["structuredContent"]["code"],
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "{body}"
    );
    assert_eq!(f.fake.calls("consent.request").len(), 1);
}

#[tokio::test]
async fn stop_session_withdraws_only_the_owner_program_shell_approval() {
    use aft_subc::testing::stop_session;
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = aft_base::config::SandboxMode::Off);
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:stop-shell-approval");
    let marker = f.head_root.join("late-approval-ran");
    let mut replies = f
        .send_tool(
            &run,
            "bash",
            json!({
                "command":format!("printf ran > '{}'", marker.display())
            }),
            9070,
            shell_permission_dispatch,
        )
        .await;
    held(&mut replies).await;
    let request = controlled.request(0).await;
    let metrics = f.metrics.lock().unwrap()[&9070].clone();
    let owner = stop_session::key_for_route(&run).unwrap();
    let carrier =
        stop_session::key_for_principal(&run.run_owner.as_ref().unwrap().run_principal)
            .unwrap();
    assert_ne!(carrier, owner);
    assert!(metrics.held_bash_calls.stop_approvals(&carrier).is_empty());
    assert_eq!(
        metrics.held_bash_calls.stop_approvals(&owner).len(),
        1,
        "the owning session can stop its held shell"
    );
    wait_for(|| !f.fake.calls("consent.withdraw").is_empty()).await;
    controlled.answer(&request, "allow_scope");
    wait_for(|| f.asks().is_empty()).await;
    assert!(
        !marker.exists(),
        "a late approval must not launch the command"
    );
    assert!(
        f.ctx.bash_background().list(0).is_empty(),
        "no shell was launched"
    );
}


fn shell_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    // The lib-test executable cannot act as the external sandbox launcher.
    // Exercise real process output delivered to scripted calls as late results,
    // not OS confinement.
    aft_engine::sandbox_spawn::with_worker_jail(false, || aft_tools::commands::bash::handle(&request, ctx))
}

#[tokio::test]
async fn sandbox_escape_codemode_head_keeps_scanner_approval() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    codemode_scanner_escape("answered", Some("run_once"), false, None).await;
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_allow_codemode_head_files_the_scanner_card_only() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = crate::config::SandboxMode::Strict;
        config.sandbox.escape = crate::config::SandboxEscape::Allow;
        config.bash_permissions = true;
    });
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:scanner-auto-escape");
    let marker = run.project_root.join("scanner-auto-escape-marker");
    let command = format!("printf x >> '{}'", marker.display());
    let corr = 9072;
    let mut replies = f
        .send_tool(
            &run,
            "bash",
            json!({
                "command": command,
                "escape_sandbox": "Write the scanner approval fixture.",
            }),
            corr,
            shell_dispatch,
        )
        .await;
    held(&mut replies).await;
    let scanner = controlled.request(0).await;
    assert_eq!(scanner["operation"], "exec", "{scanner}");
    assert_eq!(scanner["command"], command);
    assert!(!marker.exists());
    controlled.answer(&scanner, "allow_once");

    let result = tokio::select! {
        request = controlled.request(1) => panic!("unexpected second card: {request}"),
        result = late(&f, &run, corr) => result,
    };
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "x");
    assert_eq!(f.fake.calls("consent.request"), [scanner]);
}

#[tokio::test]
async fn sandbox_escape_codemode_head_never_runs_after_withdrawal_or_expiry() {
    use aft_engine::sandbox_spawn::sandbox_escape::{EXPIRED_CODE, WITHDRAWN_CODE};

    let _lock = CONSENT_TEST_LOCK.lock().await;
    codemode_scanner_escape("withdrawn", None, false, Some(WITHDRAWN_CODE)).await;
    codemode_scanner_escape("expired", None, false, Some(EXPIRED_CODE)).await;
    codemode_scanner_escape("answered", Some("run_once"), true, Some(WITHDRAWN_CODE)).await;
}

async fn codemode_scanner_escape(
    state: &str,
    choice: Option<&str>,
    end_run: bool,
    error_code: Option<&str>,
) {
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = crate::config::SandboxMode::Strict;
        config.bash_permissions = true;
    });
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:scanner-escape");
    let marker = run.project_root.join("program-escape-marker");
    let command = format!("printf x >> '{}'", marker.display());
    let corr = 9071;
    let mut replies = f
        .send_tool(
            &run,
            "bash",
            json!({
                "command": command,
                "escape_sandbox": "Write the marker with the person's login.",
            }),
            corr,
            shell_dispatch,
        )
        .await;
    held(&mut replies).await;
    let scanner = controlled.request(0).await;
    assert_eq!(scanner["operation"], "exec", "{scanner}");
    assert_eq!(scanner["command"], command);
    assert!(!marker.exists());
    controlled.answer(&scanner, "allow_once");

    let card = controlled.request(1).await;
    assert_eq!(card["kind"], "sandbox_escape", "{card}");
    assert_eq!(card["sandbox_escape"]["command"], command);
    assert!(!marker.exists());
    let card_key = card["sandbox_escape"]["call_key"].as_str().unwrap();
    let scope_key = access_grants::scope_key(&run);
    let db = f.ctx.db().unwrap();
    {
        let conn = db.lock().unwrap();
        let rows = asks::for_scope(&conn, &scope_key).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].call_key.as_deref(), Some(card_key));
        assert!(matches!(
            rows[0].approved.as_slice(),
            [Permission::Shell { .. }]
        ));
        let key = tool_provider::LedgerEdge::key(&run, &format!("program-{corr}"));
        assert_eq!(
            ledger::get(&conn, &key).unwrap().unwrap().state,
            ledger::State::Prepared
        );
    }
    assert_eq!(
        *controlled.scopes.lock().unwrap(),
        [
            selector(run.scope.as_ref().unwrap()),
            selector(f.head.scope.as_ref().unwrap()),
        ],
    );
    if end_run {
        run.run_scope.get().unwrap().end_for_test();
    }
    f.fake.answer(
        card_key,
        json!({
            "kind": "sandbox_escape",
            "state": state,
            "sandbox_escape": card["sandbox_escape"],
            "answered_choice_id": choice,
            "answered_device": choice.map(|_| "fixture-device"),
        }),
    );
    controlled.changed.notify_waiters();

    if let Some(code) = error_code {
        let result = late(&f, &run, corr).await;
        assert_eq!(result["errorCode"], code, "{result}");
        assert!(!marker.exists(), "{result}");
    } else {
        let result = tokio::select! {
            request = controlled.request(2) => panic!("unexpected ask after Run once: {request}"),
            result = late(&f, &run, corr) => result,
        };
        assert_ne!(result["isError"], true, "{result}");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "x");
        assert_eq!(f.fake.calls("consent.request"), [scanner, card]);
    }
    let conn = db.lock().unwrap();
    assert!(asks::for_scope(&conn, &scope_key).unwrap().is_empty());
}

async fn task_for(f: &Fixture, run: &RouteIdentity, corr: u64) -> String {
    let carrier = tool_provider::LedgerEdge::key(run, "").carrier;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(task) = f
                .ctx
                .bash_background()
                .task_id_for_call_key(&carrier, &format!("program-{corr}"))
            {
                return task;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the shell task is registered before handoff")
}

async fn drain_running(f: &Fixture, run: &RouteIdentity, corr: u64, writer: &WriterSender) {
    let metrics = f.metrics.lock().unwrap()[&corr].clone();
    let routes = HashMap::from([(route_key(41, 1), run.clone())]);
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if bash::answer_held_bash_calls_from_module_loop(writer, &routes, &metrics, true)
                .await
                .unwrap()
                > 0
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the run's held shell reaches the drain boundary");
}

struct KillTask(aft_engine::bash_background::BgTaskRegistry, String, String);
impl Drop for KillTask {
    fn drop(&mut self) {
        let _ = self.0.kill(&self.1, &self.2);
    }
}

fn gated_command(root: &Path) -> (String, PathBuf) {
    let release = root.join("release-shell");
    (
        format!(
            "{}; printf running-result",
            aft_base::test_gate::gate_exists(&format!("'{}'", release.display()), "sleep 0.01")
        ),
        release,
    )
}

#[tokio::test]
async fn program_reply_window_hands_off_running_output_to_one_late_result() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = aft_base::config::SandboxMode::Off);
    let run = program(&f, false, "run:reply-window");
    let window = bash::ProgramReplyWindowForTest::new();
    let (command, release) = gated_command(&run.project_root);
    let mut replies = window
        .scope(f.send_tool(
            &run,
            "bash",
            json!({"command":command,"timeout":30_000}),
            9090,
            shell_dispatch,
        ))
        .await;
    let task = task_for(&f, &run, 9090).await;
    let _kill = KillTask(
        f.ctx.bash_background().clone(),
        task.clone(),
        run.session.clone(),
    );
    // Close the reply window only after startup has reached the running wait.
    tokio::time::timeout(Duration::from_secs(10), window.armed())
        .await
        .expect("the running command arms the reply deadline");
    window.expire();
    let reply = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.header.ty, FrameType::Response);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        body,
        json!({"content":[{"type":"text","text":""}],"held":{"reason":"running","detail":{"task_id":task}}})
    );
    std::fs::write(release, "go").unwrap();
    let result = late(&f, &run, 9090).await;
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("running-result"),
        "{result}"
    );
    assert_ne!(result["isError"], true);
}

#[tokio::test]
async fn program_bash_startup_deadline_display_finishes_after_consent() {
    assert_program_bash_startup_deadline_display(true).await;
}

#[tokio::test]
async fn program_bash_startup_deadline_display_starts_and_finishes_without_a_hold() {
    assert_program_bash_startup_deadline_display(false).await;
}

async fn assert_program_bash_startup_deadline_display(needs_approval: bool) {
    use cortexkit_role_tool_display::DisplayKind;
    use subc_protocol::tool_call::{CallOrigin, ToolCallRequest};

    fn gated_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
        let response = if request.params["description"] == "Wait for shell permission" {
            shell_permission_dispatch(request, ctx)
        } else {
            shell_dispatch(request, ctx)
        };
        assert!(
            response.data["code"] == crate::protocol::ERROR_PERMISSION_REQUIRED
                || response.success && response.data["task_id"].is_string(),
            "startup fixture did not register a shell: {response:?}"
        );
        bash::ProgramReplyWindowForTest::hold_startup_response(&response);
        response
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    aft_subc::testing::register_lower_hooks();
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = crate::config::SandboxMode::Off;
        config.bash_permissions = false;
        config.experimental_bash_background = true;
    });
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:approved-startup-display");
    let corr = 9131;
    let call_key = format!("program-{corr}");
    let key = tool_provider::LedgerEdge::key(&run, &call_key);
    let (command, release) = gated_command(&run.project_root);
    // A background shell can finish after the program's startup deadline.
    let mut args = json!({"command":command,"timeout":30_000,"background":true});
    if needs_approval {
        args["description"] = json!("Wait for shell permission");
    }
    let pin = aft_subc::testing::current_bash_schema_pin();
    let mut call = ToolCallRequest::new("bash", args.clone());
    call.call_key = Some(call_key);
    call.origin = Some(
        CallOrigin::new(
            Principal::Reserved {
                module_id: "thalamus-harness".into(),
            },
            "approved-startup-display",
        )
        .with_schema_pin(pin),
    );
    let mut display = aft_subc::testing::RoutedTestSink::capture(&key, &run, &call);
    let window = bash::ProgramReplyWindowForTest::new();
    let mut replies = window
        .scope(f.send_tool(&run, "bash", args, corr, gated_dispatch))
        .await;
    if needs_approval {
        held(&mut replies).await;
        let record = display.next_summary(DisplayKind::Record).await;
        assert_eq!(record["phase"], "held", "{record}");
        controlled.answer(&controlled.request(0).await, "allow_once");
    }
    // Fire the startup deadline after the shell is committed but
    // before its normal startup response can win the race.
    let task = tokio::time::timeout(
        Duration::from_secs(10),
        window.expire_startup_after_registration(),
    )
    .await
    .expect("the shell reached the startup response gate");
    let _kill = KillTask(
        f.ctx.bash_background().clone(),
        task.clone(),
        run.session.clone(),
    );
    let result = if needs_approval {
        late(&f, &run, corr).await
    } else {
        receive_tool_reply(replies).await
    };
    assert!(
        result["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains(&task)),
        "{result}"
    );
    if !needs_approval {
        let record = display.next_summary(DisplayKind::Record).await;
        assert_eq!(record["phase"], "background_started", "{record}");
        assert_eq!(record["taskId"], task);
    }

    drop(window);
    std::fs::write(release, "go").unwrap();
    let completion = display.next_summary(DisplayKind::Completion).await;
    assert_eq!(completion["phase"], "background_finished", "{completion}");
    assert_eq!(completion["taskId"], task);
    assert_eq!(completion["exitCode"], 0);
}

#[tokio::test]
async fn program_running_hold_survives_drain_and_finishes_once_for_head_and_worker() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for worker in [false, true] {
        let f = fixture(FakeCingulate::up());
        f.ctx.update_config(|config| {
            config.sandbox.profile.head = aft_base::config::SandboxMode::Off;
            config.sandbox.profile.worker = aft_base::config::SandboxMode::Off;
        });
        let run = program(
            &f,
            worker,
            if worker {
                "run:worker-running"
            } else {
                "run:head-running"
            },
        );
        let (command, release) = gated_command(&run.project_root);
        let (writer, mut replies) = f
            .send_tool_with_writer(
                &run,
                "bash",
                json!({"command":command,"timeout":30_000}),
                9100,
                shell_dispatch,
            )
            .await;
        let task = task_for(&f, &run, 9100).await;
        let _kill = KillTask(
            f.ctx.bash_background().clone(),
            task.clone(),
            run.session.clone(),
        );
        drain_running(&f, &run, 9100, &writer).await;
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.ty, FrameType::Response);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(
            body,
            json!({"content":[{"type":"text","text":""}],"held":{"reason":"running","detail":{"task_id":task}}})
        );
        let key = tool_provider::LedgerEdge::key(&run, "program-9100");
        let db = f.ctx.db().unwrap();
        assert!(ledger::get(&db.lock().unwrap(), &key)
            .unwrap()
            .unwrap()
            .late_entry
            .is_none());
        std::fs::write(release, "go").unwrap();
        let result = late(&f, &run, 9100).await;
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("running-result"),
            "{result}"
        );
        assert_ne!(result["isError"], true);
        let conn = db.lock().unwrap();
        let row = ledger::get(&conn, &key).unwrap().unwrap();
        let scope = row.scope.unwrap();
        let custodian = row.custodian.unwrap();
        assert_eq!(scope.owner, "reserved:prefrontal");
        assert_eq!(custodian, "reserved:basal");
        let page = ledger::late_results(
            &conn,
            &custodian,
            ledger::provider_incarnation(),
            None,
            None,
            ledger::now_ms(),
            1024 * 1024,
        )
        .unwrap()
        .unwrap();
        let page: Value = serde_json::from_slice(&page).unwrap();
        assert_eq!(
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry["call_key"] == "program-9100")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn running_hold_restart_unknown_and_withdraw_are_honest() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = aft_base::config::SandboxMode::Off);
    let run = program(&f, false, "run:withdraw-running");
    let (command, _) = gated_command(&run.project_root);
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &run,
            "bash",
            json!({"command":command,"timeout":30_000}),
            9110,
            shell_dispatch,
        )
        .await;
    let task = task_for(&f, &run, 9110).await;
    let _kill = KillTask(
        f.ctx.bash_background().clone(),
        task.clone(),
        run.session.clone(),
    );
    drain_running(&f, &run, 9110, &writer).await;
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
        .await
        .unwrap()
        .unwrap();
    let held: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(held["held"]["reason"], "running");
    let key = tool_provider::LedgerEdge::key(&run, "program-9110");
    let original = ledger::get(&f.ctx.db().unwrap().lock().unwrap(), &key)
        .unwrap()
        .unwrap();
    // Keep the admitted call but omit its task record, as when a restart has
    // lost the evidence needed to determine the command's fate. Never re-run it.
    let restart = aft_engine::db::open(&f.dir.path().join("restart.db")).unwrap();
    ledger::admit(
        &restart,
        &key,
        &original.digest,
        original.scope.as_ref(),
        ledger::State::DispatchStarted,
    )
    .unwrap();
    ledger::link_task(&restart, &key, &task).unwrap();
    ledger::hold_running(&restart, &key, &task, &reply.body, true).unwrap();
    ledger::recover(&restart).unwrap();
    let recovered = ledger::get(&restart, &key).unwrap().unwrap();
    let entry: Value = serde_json::from_str(&recovered.late_entry.unwrap()).unwrap();
    assert_eq!(entry["kind"], "result");
    assert_eq!(
        entry["result"],
        json!({"content":[{"type":"text","text":format!("Task {task}: outcome unknown (AFT lost the command's result).\nCheck this task with bash_status before running the command again.")}],"isError":true,"errorCode":"outcome_unknown"})
    );
    let answer = f
        .checkout_tool(
            &run,
            "tool.withdraw",
            json!({"call_key":"program-9110"}),
            9111,
            shell_dispatch,
        )
        .await;
    assert!(answer.to_string().contains("already_started"), "{answer}");
    assert!(f
        .ctx
        .bash_background()
        .status(&task, &run.session, None, None, 0)
        .unwrap()
        .info
        .status
        .is_terminal());
    let terminal = late(&f, &run, 9110).await;
    assert_ne!(terminal["structuredContent"]["status"], "running");
    assert_ne!(terminal["structuredContent"]["exit_code"], 0);
}

/// Starts a held head-route shell call with `extra` merged into its
/// arguments, drains the module while the command still runs, and returns the
/// running task's ID with the call's result body.
async fn drained_head_shell(f: &Fixture, extra: Value, corr: u64) -> (String, Value) {
    f.ctx
        .update_config(|config| config.sandbox.profile.head = aft_base::config::SandboxMode::Off);
    let mut head = identity(&f.head_root, f.head.scope.clone());
    let data = Arc::get_mut(&mut head.0).unwrap();
    data.held_reply = true;
    // Bound by core rather than a runner that hosts heads: a runner head's
    // `background` launch is answered with its task at once (see
    // `runner_head_route`), so only another head route still holds it.
    if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
        *principal_id = Some("reserved:prefrontal".into());
    }
    let (command, _) = gated_command(&head.project_root);
    let mut arguments = json!({"command":command,"timeout":30_000});
    for (name, value) in extra.as_object().unwrap() {
        arguments[name] = value.clone();
    }
    let (writer, mut replies) = f
        .send_tool_with_writer(&head, "bash", arguments, corr, shell_dispatch)
        .await;
    let task = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(task) = f.ctx.bash_background().list(0).first() {
                return task.info.task_id.clone();
            }
            if let Ok(early) = replies.try_recv() {
                panic!("answered before a task ran: {}", String::from_utf8_lossy(&early.body));
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let _kill = KillTask(
        f.ctx.bash_background().clone(),
        task.clone(),
        head.session.clone(),
    );
    drain_running(f, &head, corr, &writer).await;
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.header.ty, FrameType::Response);
    (task, serde_json::from_slice(&reply.body).unwrap())
}

fn assert_drain_result_names_task(body: &Value, task: &str) {
    assert_eq!(body["isError"], false, "{body}");
    assert!(body.get("held").is_none(), "{body}");
    let message = body["content"][0]["text"].as_str().unwrap();
    assert_eq!(body["structuredContent"]["task_id"], task, "{body}");
    assert_eq!(body["structuredContent"]["status"], "running", "{body}");
    assert_eq!(body["structuredContent"]["output"], message, "{body}");
    assert_eq!(body["structuredContent"]["mode"], "pipes", "{body}");
    assert!(
        message.starts_with(&format!(
            "call detached; command still running in the background as {task}. "
        )),
        "{message}"
    );
    assert!(
        message.contains(&format!("bash_status({{ taskId: \"{task}\" }})"))
            && message.contains(&format!("bash_kill({{ taskId: \"{task}\" }})")),
        "{message}"
    );
    assert!(
        message.contains("\nDetached because AFT is restarting."),
        "{message}"
    );
}

#[tokio::test]
async fn head_route_returns_a_running_result_even_when_it_declares_held_replies() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());
    let (task, body) = drained_head_shell(&f, json!({}), 9120).await;
    assert_drain_result_names_task(&body, &task);
}

/// A `wait: true` call held when AFT restarts returns a running result that
/// names the task so the caller can keep waiting on it.
#[tokio::test]
async fn drained_wait_call_names_its_task() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());
    let (task, body) = drained_head_shell(&f, json!({"wait": true}), 9121).await;
    assert_drain_result_names_task(&body, &task);
}

/// A server-completed route holds a `background: true` launch rather than
/// answering it at once; drained before that answer, it names its task.
#[tokio::test]
async fn drained_background_launch_names_its_task() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());
    f.ctx
        .update_config(|config| config.experimental_bash_background = true);
    let (task, body) = drained_head_shell(&f, json!({"background": true}), 9122).await;
    assert_drain_result_names_task(&body, &task);
}

#[tokio::test]
async fn approved_running_command_does_not_spend_the_permission_allowance() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = aft_base::config::SandboxMode::Off);
    let controlled = Controlled::install(f.fake.clone());
    let mut run = program(&f, false, "run:approved-long");
    Arc::get_mut(&mut run.0).unwrap().held_update = true;
    let (command, release) = gated_command(&run.project_root);
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &run,
            "bash",
            json!({"command":command,"timeout":30_000}),
            9130,
            shell_permission_dispatch,
        )
        .await;
    held(&mut replies).await;
    let request = controlled.request(0).await;
    controlled.answer(&request, "allow_once");
    let task = task_for(&f, &run, 9130).await;
    let updates: i64 = f.ctx.db().unwrap().lock().unwrap().query_row("SELECT count(*) FROM call_ledger_updates WHERE call_key='program-9130' AND json_extract(entry,'$.held.reason')='running'", [], |row| row.get(0)).unwrap();
    assert_eq!(updates, 1);
    let _kill = KillTask(f.ctx.bash_background().clone(), task, run.session.clone());
    run.run_scope
        .get()
        .unwrap()
        .permission_budget
        .advance(Duration::from_secs(11 * 60));
    assert!(!run
        .run_scope
        .get()
        .unwrap()
        .permission_budget
        .remaining()
        .is_zero());
    drain_running(&f, &run, 9130, &writer).await;
    assert!(
        replies.try_recv().is_err(),
        "an existing consent hold is not replaced by another held reply"
    );
    std::fs::write(release, "go").unwrap();
    assert_ne!(late(&f, &run, 9130).await["isError"], true);
}
#[tokio::test]
async fn stop_session_owns_the_terminal_when_program_denial_is_ready_to_send() {
    use aft_subc::testing::bash::{DenialHandoffGate, TEST_DENIAL_HANDOFF};
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| config.sandbox.profile.head = aft_base::config::SandboxMode::Off);
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:denial-stop");
    let gate = Arc::new(DenialHandoffGate::default());
    let mut replies = TEST_DENIAL_HANDOFF.scope(gate.clone(), f.send_tool(
        &run, "bash", json!({"command":"printf not-executed"}), 9072, shell_permission_dispatch,
    )).await;
    held(&mut replies).await;
    let ask = controlled.request(0).await;
    controlled.answer(&ask, "deny");
    tokio::time::timeout(Duration::from_secs(30), gate.ready.notified()).await.expect("denial is ready before stop claims the reply");
    let metrics = f.metrics.lock().unwrap()[&9072].clone();
    let owner = aft_subc::testing::stop_session::key_for_route(&run).unwrap();
    let terminals = metrics.held_bash_calls.stop_approvals(&owner);
    assert_eq!(terminals.len(), 1, "stop owns exactly one terminal");
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(30), gate.done.notified()).await.unwrap();
    assert_eq!(*gate.terminal.lock().unwrap(), Some(false), "the denial must not send a second terminal");
}
