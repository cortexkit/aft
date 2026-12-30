#[tokio::test]
async fn standalone_plugins_receive_in_process_two_phase_ask_without_cingulate() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture_in(
        FakeCingulate::up(),
        tempfile::tempdir_in(aft_base::test_support::manifest_dir()).unwrap(),
    );
    let target = f.head_root.join("shared.txt");
    for (harness, role) in [
        ("opencode", tool_provider::RouteRole::Legacy),
        ("pi", tool_provider::RouteRole::Legacy),
        ("opencode", tool_provider::RouteRole::ToolProviderV1),
        ("pi", tool_provider::RouteRole::ToolProviderV1),
    ] {
        let mut route = identity(&f.worker.project_root, None);
        let inner = Arc::get_mut(&mut route.0).unwrap();
        inner.harness = harness.into();
        inner.role = role;
        let reply = f.read(&route, &target, 17).await;
        assert_eq!(code(&reply), "permission_required", "{harness}: {reply}");
        assert!(!text(&reply).contains("head-owned contents"));
        let response = &reply["structuredContent"];
        let grant = response["asks"][0]["grant_id"].as_str().unwrap();
        let mut replies = f
            .send_tool(
                &route,
                "read",
                json!({
                    "filePath": target, "permissions_granted": [grant]
                }),
                18,
                read_dispatch,
            )
            .await;
        let frame = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let allowed: Value = serde_json::from_slice(&frame.body).unwrap();
        assert!(text(&allowed).contains("head-owned contents"), "{allowed}");
        assert!(f.fake.calls("consent.request").is_empty());
    }
}

#[tokio::test]
async fn standalone_plugin_exemptions_skip_outside_asks_for_both_protocol_versions() {
    use aft_base::protocol::BgTaskStatus;
    use aft_engine::bash_background::persistence::{task_paths, write_task, PersistedTask};
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture_in(
        FakeCingulate::up(),
        tempfile::tempdir_in(aft_base::test_support::manifest_dir()).unwrap(),
    );
    let scratch = tempfile::tempdir().unwrap();
    let scratch_file = scratch.path().join("scratch.txt");
    std::fs::write(&scratch_file, "scratch contents").unwrap();
    let storage = f.ctx.storage_dir();
    let paths = task_paths(&storage, "standalone", "bash-5a57a11e01234567").unwrap();
    let mut task = PersistedTask::starting(
        "bash-5a57a11e01234567".into(),
        "standalone".into(),
        "fixture".into(),
        f.worker.project_root.clone(),
        Some(f.worker.project_root.clone()),
        None,
        false,
        false,
    );
    task.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task(&paths.json, &task).unwrap();
    std::fs::write(&paths.stdout, "owned task output").unwrap();
    std::fs::write(&paths.stderr, "").unwrap();
    std::fs::write(&paths.exit, "0\n").unwrap();
    f.ctx
        .bash_background()
        .replay_session(&storage, "standalone")
        .unwrap();
    assert!(!aft_base::system_temp::is_system_temp_path(&paths.stdout));
    for role in [
        tool_provider::RouteRole::Legacy,
        tool_provider::RouteRole::ToolProviderV1,
    ] {
        let mut route = identity(&f.worker.project_root, None);
        let inner = Arc::get_mut(&mut route.0).unwrap();
        inner.harness = "opencode".into();
        inner.role = role;
        for (corr, target, contents) in [
            (71, &scratch_file, "scratch contents"),
            (72, &paths.stdout, "owned task output"),
        ] {
            let reply = f.read(&route, target, corr).await;
            assert_eq!(reply["isError"], false, "{reply}");
            assert!(text(&reply).contains(contents), "{reply}");
            assert_ne!(code(&reply), "permission_required");
        }
    }
    assert!(f.fake.calls("consent.request").is_empty());
}

async fn standalone_reply(replies: &mut mpsc::Receiver<WriterFrame>) -> Value {
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
        .await
        .unwrap()
        .unwrap();
    serde_json::from_slice(&reply.body).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn standalone_plugin_permission_reply_survives_slow_directory_scope_probe() {
    fn read_after_slow_scope_probe(request: RawRequest, ctx: &AppContext) -> Response {
        let path = PathBuf::from(request.params["file"].as_str().unwrap());
        // Stall the directory-scope helper itself. Read preparation can use
        // other helpers for the same directory before reaching the scope probe.
        directory_scope_with(
            &AccessGrant {
                path,
                kind: GrantKind::File,
                operation: AccessOperation::Read,
            },
            |_, _| {
                std::thread::sleep(Duration::from_millis(350));
                Some(false)
            },
        );
        // The plugin read uses the cached scope if the probe succeeded. If the
        // probe timed out, its I/O failure stays on the tool call and is reported.
        read_dispatch(request, ctx)
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    assert_eq!(directory_scope_probe_budget(), Duration::from_millis(250));

    for (use_fixture_budget, expected_code) in [(false, "read_blocked"), (true, "permission_required")] {
        let f = fixture_in(
            FakeCingulate::up(),
            tempfile::tempdir_in(aft_base::test_support::manifest_dir()).unwrap(),
        );
        let f = if use_fixture_budget {
            f
        } else {
            f.with_production_directory_scope_probe_budget()
        };
        let mut route = identity(&f.worker.project_root, None);
        let inner = Arc::get_mut(&mut route.0).unwrap();
        inner.harness = "opencode".into();
        inner.role = tool_provider::RouteRole::Legacy;
        let reply = f
            .checkout_tool(
                &route,
                "read",
                json!({"path": f.head_root.join("shared.txt")}),
                80,
                read_after_slow_scope_probe,
            )
            .await;
        assert_eq!(code(&reply), expected_code, "{reply}");
        if use_fixture_budget {
            assert_eq!(
                reply["structuredContent"]["asks"][0]["patterns"][0],
                json!(f.head_root.join("*")),
                "the successful probe should offer the directory: {reply}"
            );
        }
        wait_for_scope_probe_idle().await;
    }
}

#[tokio::test]
async fn standalone_plugin_tokens_reject_forgery_replay_and_different_capabilities() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture_in(
        FakeCingulate::up(),
        tempfile::tempdir_in(aft_base::test_support::manifest_dir()).unwrap(),
    );
    let target = f.head_root.join("shared.txt");
    let other = f.head_root.join("other.txt");
    std::fs::write(&other, "other protected contents").unwrap();
    for harness in ["opencode", "pi"] {
        let mut route = identity(&f.worker.project_root, None);
        let inner = Arc::get_mut(&mut route.0).unwrap();
        inner.harness = harness.into();
        inner.role = tool_provider::RouteRole::Legacy;
        let forged = format!(
            "outside:{}",
            serde_json::to_string(&AccessGrant {
                path: target.clone(),
                kind: GrantKind::File,
                operation: AccessOperation::Read
            })
            .unwrap()
        );
        let (_, mut replies) = f
            .send_tool_with_writer(
                &route,
                "read",
                json!({"path":target,"permissions_granted":[forged.clone()]}),
                81,
                read_dispatch,
            )
            .await;
        let ask = standalone_reply(&mut replies).await;
        assert_eq!(code(&ask), "permission_required", "{harness}: {ask}");
        let token = ask["structuredContent"]["asks"][0]["grant_id"]
            .as_str()
            .unwrap();
        assert_ne!(
            token, forged,
            "issued authority must not be the predictable grant encoding"
        );
        let (_, mut replies) = f
            .send_tool_with_writer(
                &route,
                "read",
                json!({"path":other,"permissions_granted":[token]}),
                82,
                read_dispatch,
            )
            .await;
        assert_eq!(
            code(&standalone_reply(&mut replies).await),
            "permission_required"
        );
        let ask = f.read(&route, &target, 83).await;
        let token = ask["structuredContent"]["asks"][0]["grant_id"]
            .as_str()
            .unwrap();
        let (_, mut replies) = f
            .send_tool_with_writer(
                &route,
                "read",
                json!({"path":target,"permissions_granted":[token]}),
                84,
                read_dispatch,
            )
            .await;
        assert!(text(&standalone_reply(&mut replies).await).contains("head-owned contents"));
        let (_, mut replies) = f
            .send_tool_with_writer(
                &route,
                "read",
                json!({"path":target,"permissions_granted":[token]}),
                85,
                read_dispatch,
            )
            .await;
        assert_eq!(
            code(&standalone_reply(&mut replies).await),
            "permission_required"
        );
        #[cfg(unix)]
        {
            let ask = f.read(&route, &target, 88).await;
            let token = ask["structuredContent"]["asks"][0]["grant_id"]
                .as_str()
                .unwrap();
            let (_, mut replies) = f
                .send_tool_with_writer(
                    &route,
                    "write",
                    json!({"path":target,"content":"not approved","permissions_granted":[token]}),
                    89,
                    scope_dispatch,
                )
                .await;
            assert_eq!(
                code(&standalone_reply(&mut replies).await),
                "permission_required"
            );
            assert!(std::fs::read_to_string(&target)
                .unwrap()
                .contains("head-owned contents"));
        }
    }
}

#[tokio::test]
async fn standalone_deferred_bash_carries_claimed_plugin_route() {
    fn routed_bash(request: RawRequest, ctx: &AppContext) -> Response {
        let target = Path::new(request.params["command"].as_str().unwrap());
        if let Err(response) = ctx.validate_read_path(&request.id, request.session(), target) {
            return response;
        }
        Response::success(
            &request.id,
            json!({"output":std::fs::read_to_string(target).unwrap(), "exit_code":0}),
        )
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture_in(
        FakeCingulate::up(),
        tempfile::tempdir_in(aft_base::test_support::manifest_dir()).unwrap(),
    );
    let target = f.head_root.join("shared.txt");
    let mut route = identity(&f.worker.project_root, None);
    Arc::get_mut(&mut route.0).unwrap().harness = "opencode".into();
    let read_ask = f.read(&route, &target, 96).await;
    let read_token = read_ask["structuredContent"]["asks"][0]["grant_id"]
        .as_str()
        .unwrap();
    let (_, mut replies) = f
        .send_tool_with_writer(
            &route,
            "bash",
            json!({"command":target,"permissions_granted":[read_token]}),
            97,
            routed_bash,
        )
        .await;
    let ask = standalone_reply(&mut replies).await;
    assert_eq!(
        code(&ask),
        "permission_required",
        "a read-tool token must not authorize bash: {ask}"
    );
    let token = ask["structuredContent"]["asks"][0]["grant_id"]
        .as_str()
        .unwrap();
    let (_, mut replies) = f
        .send_tool_with_writer(
            &route,
            "bash",
            json!({"command":target,"permissions_granted":[token]}),
            98,
            routed_bash,
        )
        .await;
    let reply = standalone_reply(&mut replies).await;
    assert_eq!(reply["isError"], false, "{reply}");
    assert!(text(&reply).contains("head-owned contents"), "{reply}");
}

#[tokio::test]
async fn standalone_untrusted_arguments_cannot_replace_a_consumer_approval() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture_in(
        FakeCingulate::up(),
        tempfile::tempdir_in(aft_base::test_support::manifest_dir()).unwrap(),
    );
    let target = f.head_root.join("shared.txt");
    let mut plugin = identity(&f.worker.project_root, None);
    Arc::get_mut(&mut plugin.0).unwrap().harness = "opencode".into();
    let ask = f.read(&plugin, &target, 86).await;
    let issued = ask["structuredContent"]["asks"][0]["grant_id"]
        .as_str()
        .unwrap();
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    inner.role = tool_provider::RouteRole::Legacy;
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &route,
            "read",
            json!({"path":target,"permissions_granted":[issued]}),
            87,
            read_dispatch,
        )
        .await;
    let reverse = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reverse.header.ty,
        FrameType::Request,
        "tool arguments cannot stand in for elicitation"
    );
    let answer = Frame::build_with_version(
        reverse.header.ver,
        FrameType::Response,
        reverse.header.flags,
        41,
        1,
        reverse.header.corr,
        serde_json::to_vec(&json!({"decision":"deny"})).unwrap(),
    )
    .unwrap();
    assert!(standalone::reply(&writer, &answer));
    let denied = standalone_reply(&mut replies).await;
    assert_eq!(denied["isError"], true);
    assert!(!text(&denied).contains("head-owned contents"));
}

#[cfg(unix)]
#[tokio::test]
async fn standalone_plugin_preview_renews_approval_once_for_apply() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture_in(
        FakeCingulate::up(),
        tempfile::tempdir_in(aft_base::test_support::manifest_dir()).unwrap(),
    );
    let target = f.head_root.join("shared.txt");
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.harness = "opencode".into();
    inner.role = tool_provider::RouteRole::Legacy;
    let args = json!({"path":target, "content":"approved mutation"});
    let (_, mut replies) = f
        .send_tool_options(
            &route,
            "write",
            args.clone(),
            91,
            scope_dispatch,
            true,
            None,
        )
        .await;
    let ask = standalone_reply(&mut replies).await;
    let token = ask["structuredContent"]["asks"][0]["grant_id"]
        .as_str()
        .unwrap();
    let mut approved = args.clone();
    approved["permissions_granted"] = json!([token]);
    let (_, mut replies) = f
        .send_tool_options(&route, "write", approved, 92, scope_dispatch, true, None)
        .await;
    let preview = standalone_reply(&mut replies).await;
    assert_eq!(preview["isError"], false, "{preview}");
    assert!(std::fs::read_to_string(&target)
        .unwrap()
        .contains("head-owned contents"));
    let renewal = preview["structuredContent"]["permissions_continuation"][0]
        .as_str()
        .unwrap();
    assert_ne!(renewal, token);
    let mut apply = args;
    apply["permissions_granted"] = json!([renewal]);
    let (_, mut replies) = f
        .send_tool_options(
            &route,
            "write",
            apply.clone(),
            93,
            scope_dispatch,
            false,
            None,
        )
        .await;
    let result = standalone_reply(&mut replies).await;
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "approved mutation"
    );
    let (_, mut replies) = f
        .send_tool_options(&route, "write", apply, 94, scope_dispatch, false, None)
        .await;
    assert_eq!(
        code(&standalone_reply(&mut replies).await),
        "permission_required"
    );
}

#[tokio::test]
async fn standalone_reverse_allow_rechecks_cancellation_before_rerun() {
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    fn counted_read(request: RawRequest, ctx: &AppContext) -> Response {
        RUNS.fetch_add(1, Ordering::SeqCst);
        read_dispatch(request, ctx)
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    RUNS.store(0, Ordering::SeqCst);
    let f = fixture(FakeCingulate::up());
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    inner.role = tool_provider::RouteRole::Legacy;
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &route,
            "read",
            json!({"path":f.head_root.join("shared.txt")}),
            95,
            counted_read,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    let cancel = f.connection_cancel.clone();
    standalone::before_rerun_for_test(Some(Box::new(move || cancel.cancel())));
    let answer = Frame::build_with_version(
        ask.header.ver,
        FrameType::Response,
        ask.header.flags,
        41,
        1,
        ask.header.corr,
        serde_json::to_vec(&json!({"decision":"allow"})).unwrap(),
    )
    .unwrap();
    assert!(standalone::reply(&writer, &answer));
    wait_for(|| !active_tool_call_is_registered(&f.active, route_key(41, 1), 95)).await;
    assert_eq!(
        RUNS.load(Ordering::SeqCst),
        1,
        "an allow must not dispatch after cancellation"
    );
}

#[tokio::test]
async fn standalone_no_ui_denies_without_cingulate() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let target = f.head_root.join("shared.txt");
    for trust in [BindTrust::FirstParty, BindTrust::Untrusted] {
        let mut route = identity(&f.worker.project_root, None);
        Arc::get_mut(&mut route.0).unwrap().trust = trust;
        let reply = f.read(&route, &target, 19).await;
        if trust == BindTrust::FirstParty {
            assert_eq!(code(&reply), "path_outside_root", "{reply}");
        } else {
            assert_eq!(reply["isError"], true, "{reply}");
            assert!(text(&reply).contains("outside the project root"));
        }
        assert!(!text(&reply).contains("head-owned contents"));
    }
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn audit2_plugin_token_cannot_cross_routes_or_sessions() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture_in(
        FakeCingulate::up(),
        tempfile::tempdir_in(aft_base::test_support::manifest_dir()).unwrap(),
    );
    let target = f.head_root.join("shared.txt");
    let mut a = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut a.0).unwrap();
    inner.harness = "opencode".into();
    inner.role = tool_provider::RouteRole::Legacy;
    let ask = f.read(&a, &target, 181).await;
    assert_eq!(code(&ask), "permission_required");
    let token = ask["structuredContent"]["asks"][0]["grant_id"]
        .as_str()
        .unwrap();
    let mut b = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut b.0).unwrap();
    inner.harness = "opencode".into();
    inner.session = "session-B".into();
    inner.role = tool_provider::RouteRole::Legacy;
    if let AuthenticatedPrincipal::RouteBind { session_id, .. } = &mut inner.spawn_principal {
        *session_id = "session-B".into();
    }
    let (_, mut replies) = f
        .send_tool_with_writer(
            &b,
            "read",
            json!({"path":target,"permissions_granted":[token]}),
            182,
            read_dispatch,
        )
        .await;
    let response = standalone_reply(&mut replies).await;
    assert_eq!(code(&response), "permission_required", "{response}");
    let (_, mut replies) = f
        .send_tool_with_writer(
            &a,
            "read",
            json!({"path":target,"permissions_granted":[token]}),
            183,
            read_dispatch,
        )
        .await;
    assert!(text(&standalone_reply(&mut replies).await).contains("head-owned contents"));
}

#[tokio::test]
async fn standalone_untrusted_reverse_asks_then_reads_once_without_cingulate() {
    fn read_with_fixture_cap(request: RawRequest, ctx: &AppContext) -> Response {
        let budget = aft_base::bounded_io::current().expect("tool job has a budget");
        assert_eq!(budget.access_budget_for_test(), crate::fixture_io::ACCESS_CAP);
        read_dispatch(request, ctx)
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let target = f.head_root.join("shared.txt");
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &route,
            "read",
            json!({"filePath": target}),
            20,
            read_with_fixture_cap,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask.header.ty, FrameType::Request);
    let body: Value = serde_json::from_slice(&ask.body).unwrap();
    assert_eq!(body["method"], BASH_ELICITATION_CREATE_METHOD);
    assert_eq!(body["params"]["_meta"]["aft"]["tool"], "read");
    let answer = Frame::build_with_version(
        ask.header.ver,
        FrameType::Response,
        ask.header.flags,
        41,
        1,
        ask.header.corr,
        serde_json::to_vec(&json!({"decision":"allow"})).unwrap(),
    )
    .unwrap();
    let (other, _other_rx) = mpsc::channel(8);
    assert!(
        !standalone::reply(&other, &answer),
        "another connection cannot approve"
    );
    assert!(standalone::reply(&writer, &answer));
    assert!(
        !standalone::reply(&writer, &answer),
        "the approval is single use"
    );
    let result = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.header.ty, FrameType::Response);
    let result: Value = serde_json::from_slice(&result.body).unwrap();
    assert!(text(&result).contains("head-owned contents"), "{result}");
    assert!(f.fake.calls("consent.request").is_empty());
    let (_writer, mut again) = f
        .send_tool_with_writer(
            &route,
            "read",
            json!({"filePath": target}),
            21,
            read_dispatch,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), again.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask.header.ty, FrameType::Request, "a later call asks again");
    f.connection_cancel.cancel();
}

fn write_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    aft_tools::commands::write::handle_write(&request, ctx)
}

/// An MCP app's own approval dialog may approve one outside-project write.
/// The dialog offers no folder choice and the approval covers only this call:
/// nothing is saved as a standing grant, so a second write in the same folder
/// asks again.
#[tokio::test]
async fn standalone_untrusted_reverse_asks_then_writes_once_without_cingulate() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let target = f.head_root.join("written.txt");
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &route,
            "write",
            json!({"path": target, "content": "approved outside write\n"}),
            30,
            write_dispatch,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask.header.ty, FrameType::Request);
    let body: Value = serde_json::from_slice(&ask.body).unwrap();
    assert_eq!(body["method"], BASH_ELICITATION_CREATE_METHOD);
    assert_eq!(body["params"]["_meta"]["aft"]["tool"], "write");
    assert_eq!(
        body["params"]["_meta"]["aft"]["asks"],
        json!([{"kind": "external_directory", "path": target, "operation": "write"}])
    );
    assert!(
        body["params"]["message"]
            .as_str()
            .is_some_and(|message| message.ends_with(" once?")),
        "{body}"
    );
    assert!(!target.exists(), "nothing is written before the answer");
    assert!(standalone::reply(&writer, &allow_frame(&ask)));
    let result = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.header.ty, FrameType::Response);
    let result: Value = serde_json::from_slice(&result.body).unwrap();
    assert_ne!(result["isError"], json!(true), "{result}");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "approved outside write\n"
    );
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(f.worker_grants().is_empty());

    let second = f.head_root.join("second.txt");
    let (_writer, mut again) = f
        .send_tool_with_writer(
            &route,
            "write",
            json!({"path": second, "content": "unapproved\n"}),
            31,
            write_dispatch,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), again.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ask.header.ty,
        FrameType::Request,
        "a later write asks again"
    );
    let body: Value = serde_json::from_slice(&ask.body).unwrap();
    assert_eq!(
        body["params"]["_meta"]["aft"]["asks"][0]["path"],
        json!(second)
    );
    assert!(!second.exists());
    f.connection_cancel.cancel();
}

#[tokio::test]
async fn standalone_untrusted_reverse_denial_keeps_path_error() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &route,
            "read",
            json!({"filePath": f.head_root.join("shared.txt")}),
            22,
            read_dispatch,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    let answer = Frame::build_with_version(
        ask.header.ver,
        FrameType::Response,
        ask.header.flags,
        41,
        1,
        ask.header.corr,
        serde_json::to_vec(&json!({"decision":"deny"})).unwrap(),
    )
    .unwrap();
    assert!(standalone::reply(&writer, &answer));
    let result = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    let result: Value = serde_json::from_slice(&result.body).unwrap();
    assert_eq!(result["isError"], true, "{result}");
    assert!(text(&result).contains("outside-path access was not approved"));
    assert!(!text(&result).contains("head-owned contents"));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn consent_cingulate_down_returns_access_unavailable_never_a_host_prompt() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(Arc::new(FakeCingulate::default()));
    let reply = f.read(&f.worker, &f.head_root.join("shared.txt"), 7).await;
    assert_eq!(code(&reply), "access_unavailable", "{reply}");
    assert!(!reply.to_string().contains("permission_required"));
    assert!(!text(&reply).contains("head-owned contents"));
}

#[tokio::test]
async fn consent_head_answer_is_rechecked_against_the_current_head_policy() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let directory = f.dir.path().join("delegated");
    std::fs::create_dir(&directory).unwrap();
    let target = directory.join("elsewhere.txt");
    std::fs::write(&target, "unheld contents").unwrap();
    let head_grant = AccessGrant {
        path: aft_base::policy_path::policy_path(&directory),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    {
        let db = f.ctx.db().unwrap();
        aft_engine::db::access_grants::insert(
            &db.lock().unwrap(),
            &access_grants::scope_key(&f.head),
            &head_grant,
        )
        .unwrap();
    }
    let pending = f.read(&f.worker, &target, 7).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["head_policy"], "allow");
    assert_eq!(request["pattern"], pattern(&head_grant));
    // The head's only covering grant is revoked while the ask is pending.
    {
        let db = f.ctx.db().unwrap();
        aft_engine::db::access_grants::revoke(
            &db.lock().unwrap(),
            &access_grants::scope_key(&f.head),
            &head_grant.path,
        )
        .unwrap();
        // The head still holds the file, but cannot delegate its former tree.
        aft_engine::db::access_grants::insert(
            &db.lock().unwrap(),
            &access_grants::scope_key(&f.head),
            &AccessGrant {
                path: aft_base::policy_path::policy_path(&target),
                kind: GrantKind::File,
                operation: AccessOperation::Read,
            },
        )
        .unwrap();
    }
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state": "settled", "outcome": "allow_scope", "answered_by": "head"}),
    );
    let declined = f.settled_read(&f.worker, &target, 8).await;
    assert_eq!(code(&declined), "access_declined", "{declined}");
    assert!(!text(&declined).contains("unheld contents"));
    assert!(f.worker_grants().is_empty(), "no worker grant is recorded");
    assert!(f.asks().is_empty());
}

#[tokio::test]
async fn consent_user_answer_is_not_rechecked_against_the_head() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let target = f.dir.path().join("elsewhere.txt");
    let pending = f.read(&f.worker, &target, 7).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let request = &f.fake.calls("consent.request")[0];
    assert_eq!(request["head_policy"], "not_held");
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state": "settled", "outcome": "allow_once", "answered_by": "user"}),
    );
    let allowed = f.settled_read(&f.worker, &target, 8).await;
    assert!(text(&allowed).contains("unheld contents"), "{allowed}");
}

#[tokio::test]
async fn consent_stamped_head_with_explicit_ask_requests_user_and_full_access_opts_out() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Ask
    });
    let target = f.dir.path().join("elsewhere.txt");
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let pending = f.read(&f.head, &target, 6).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 1);
    assert!(requests[0].get("head_policy").is_none());
    f.fake.answer(
        requests[0]["call_key"].as_str().unwrap(),
        json!({"state":"settled","outcome":"allow_once","answered_by":"user"}),
    );
    let reply = f.settled_read(&f.head, &target, 7).await;
    assert!(text(&reply).contains("unheld contents"), "{reply}");
    let count = f.fake.calls("consent.request").len();
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"full-access"}}),
        &f.head,
        &f.ctx,
    )
    .unwrap();
    let reply = f.read(&f.head, &target, 8).await;
    assert!(text(&reply).contains("unheld contents"), "{reply}");
    assert_eq!(f.fake.calls("consent.request").len(), count);
}

#[tokio::test]
async fn consent_cancel_and_route_close_withdraw_but_a_transport_drop_keeps_the_ask() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(8)));
    let target = f.head_root.join("shared.txt");
    let fake = Arc::clone(&f.fake);

    // Cancel: the held call's ask is withdrawn and forgotten.
    let _replies = f.send_read(&f.worker, &target, 7).await;
    wait_for(|| fake.calls("consent.request").len() == 1).await;
    assert!(cancel_active_tool_call(&f.active, &f.executor, route_key(41, 1), 7, "test").is_some());
    wait_for(|| fake.calls("consent.withdraw").len() == 1).await;
    wait_for(|| f.asks().is_empty()).await;

    // Route close (the consumer's Goodbye) withdraws too.
    let _replies = f.send_read(&f.worker, &target, 8).await;
    wait_for(|| fake.calls("consent.request").len() == 2).await;
    note_route_closed(route_key(41, 1));
    wait_for(|| fake.calls("consent.withdraw").len() == 2).await;
    wait_for(|| f.asks().is_empty()).await;

    // A transport drop detaches without withdrawing; the retry re-sends the
    // persisted call key.
    let _replies = f.send_read(&f.worker, &target, 9).await;
    wait_for(|| fake.calls("consent.request").len() == 3).await;
    let call_key = fake.calls("consent.request")[2]["call_key"].clone();
    // Connection teardown cancels the connection first, then drops its calls.
    f.connection_cancel.cancel();
    cancel_all_active_tool_calls(&f.active, &f.executor, "connection teardown");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(fake.calls("consent.withdraw").len(), 2);
    assert_eq!(f.asks().len(), 1);
    assert_eq!(f.asks()[0].call_key.as_deref(), call_key.as_str());
}

#[tokio::test]
async fn consent_same_key_retry_replays_the_recorded_access_pending() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let held = f.read(&f.worker, &f.head_root.join("shared.txt"), 7).await;
    assert_eq!(code(&held), "access_pending");
    // The ledger records a keyed call's terminal frame and replays it for a
    // retry under the same transport call key; it never re-dispatches.
    let db = f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let key = aft_engine::db::call_ledger::Key {
        carrier: "reserved:broca".into(),
        call_key: "transport-key".into(),
    };
    use aft_engine::db::call_ledger::{admit, settle, Admission, RecordedFrame, State};
    assert!(matches!(
        admit(&conn, &key, "digest", None, State::DispatchStarted).unwrap(),
        Admission::New
    ));
    let recorded = RecordedFrame {
        ty: FrameType::Response,
        body: serde_json::to_vec(&held).unwrap(),
    };
    assert!(settle(&conn, &key, &recorded, "access_pending", None, 1).unwrap());
    let Admission::Repeat(row) =
        admit(&conn, &key, "digest", None, State::DispatchStarted).unwrap()
    else {
        panic!("a same-key retry is a repeat");
    };
    assert_eq!(row.state, State::Settled);
    let replayed: Value = serde_json::from_slice(&row.frame.unwrap().body).unwrap();
    assert_eq!(code(&replayed), "access_pending");
}

fn normalize_access_pending_wire(wire: &str, request_id: &str, target_path: &str) -> String {
    let encoded_target_path = serde_json::to_string(target_path).unwrap();
    let escaped_target_path = encoded_target_path
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
        .unwrap();
    wire.replace(request_id, "${REQUEST_ID}")
        .replace(escaped_target_path, "${HEAD_ROOT}/shared.txt")
}

#[test]
fn access_pending_target_normalization_handles_windows_paths() {
    let target_path = r"C:\worker\head\shared.txt";
    let encoded_target_path = serde_json::to_string(target_path).unwrap();
    let escaped_target_path = encoded_target_path
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
        .unwrap();
    let wire = format!(
        r#"{{"id":"subc-41-7","message":"read {escaped_target_path}","path":"{escaped_target_path}"}}"#
    );

    assert_eq!(
        normalize_access_pending_wire(&wire, "subc-41-7", target_path),
        r#"{"id":"${REQUEST_ID}","message":"read ${HEAD_ROOT}/shared.txt","path":"${HEAD_ROOT}/shared.txt"}"#
    );
}

#[cfg(unix)]
#[tokio::test]
async fn access_pending_wire_matches_golden_vector() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let outside = f.head_root.join("shared.txt");
    assert!(!outside.starts_with(&f.worker.project_root));
    let mut replies = f.send_read(&f.worker, &outside, 7).await;
    let reply = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .expect("the call ends with one terminal frame")
        .expect("writer stays open");
    let wire = String::from_utf8(reply.body.clone()).unwrap();
    let body: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["isError"], true);
    assert_eq!(code(&body), "access_pending");
    assert!(body.get("errorCode").is_none());
    assert!(body["structuredContent"].get("elicitation_id").is_none());

    // JSON escapes Windows separators, so replace the escaped path in-place to preserve every other wire byte.
    let request_id = body["structuredContent"]["id"].as_str().unwrap();
    let target_path = body["structuredContent"]["ask"]["path"].as_str().unwrap();
    assert!(body["structuredContent"]["message"]
        .as_str()
        .unwrap()
        .contains(target_path));
    let wire = normalize_access_pending_wire(&wire, request_id, target_path);
    assert_eq!(
        wire.as_bytes(),
        include_bytes!("../../../../../../test-vectors/access-pending-v1/worker-read-outside.json")
    );
}

#[tokio::test]
async fn access_pending_renderer_wire_matches_golden_vector_without_consent() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let outside = f.head_root.join("shared.txt");
    // The consent service cannot express native Windows drive/UNC paths.
    // Every platform still pins the exact pending reply bytes through AFT's
    // production message builder and transport serializer, without an ask.
    let call = HeldCall {
        reply_deadline: Instant::now() + Duration::from_secs(5),
        identity: f.worker.clone(),
        tool: "read".into(),
        arguments: json!({"filePath":outside}),
        request_id: "subc-41-7".into(),
        executor: Arc::clone(&f.executor),
        route: RouteChannel {
            channel: 41,
            epoch: 1,
        },
        corr: 7,
        active: Arc::clone(&f.active),
        connection_cancel: f.connection_cancel.clone(),
        drain: drain::ModuleDrainWindow::default(),
        ledger_key: None,
        shell_claim: None,
    };
    let grant = AccessGrant {
        path: outside.clone(),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let result = finish_tool_call_response(
        "read",
        &aft_tools::subc_format::FormatContext::default(),
        pending_answer(&call, &Permission::File(grant.clone())),
        false,
        None,
        None,
    );
    let frame = aft_subc::testing::wire::build_tool_response_frame(
        PROTOCOL_VERSION,
        call.route,
        call.corr,
        control_flags(),
        &result,
        BindTrust::FirstParty,
    )
    .unwrap();
    let wire = String::from_utf8(frame.frame.body).unwrap();
    let body: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["isError"], true);
    assert_eq!(code(&body), "access_pending");
    assert!(body.get("errorCode").is_none());
    assert!(body["structuredContent"].get("elicitation_id").is_none());
    let request_id = body["structuredContent"]["id"].as_str().unwrap();
    let target_path = body["structuredContent"]["ask"]["path"].as_str().unwrap();
    assert!(body["structuredContent"]["message"]
        .as_str()
        .unwrap()
        .contains(target_path));
    let wire = normalize_access_pending_wire(&wire, request_id, target_path);
    assert_eq!(
        wire.as_bytes(),
        include_bytes!("../../../../../../test-vectors/access-pending-v1/worker-read-outside.json")
    );
    assert!(f.fake.calls("consent.request").is_empty());
}

#[test]
fn consent_routes_asks_by_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let worker = identity(dir.path(), Some(stamp("w", "worker", Some("h"))));
    let head = identity(dir.path(), Some(stamp("h", "head", None)));
    let head_run = identity(dir.path(), Some(stamp("r", "ephemeral", None)));
    let worker_run = identity(dir.path(), Some(stamp("r", "ephemeral", Some("w"))));
    let standalone = identity(dir.path(), None);
    let mut foreign = stamp("x", "worker", Some("h"));
    foreign.owner = Principal::Direct;
    let foreign = identity(dir.path(), Some(foreign));
    for (identity, asks) in [
        (&worker, true),
        (&worker_run, true),
        (&head, true),
        (&head_run, true),
        (&standalone, false),
        (&foreign, false),
    ] {
        assert_eq!(
            matches!(access_grants::ask_route(identity), AskRoute::Consent { .. }),
            asks
        );
    }
}

#[test]
fn consent_hold_budget_is_capped_at_100_seconds() {
    assert_eq!(declared_hold_budget(None), Duration::from_secs(20));
    assert_eq!(
        declared_hold_budget(Some(Duration::from_secs(1_800))),
        Duration::from_secs(100)
    );
}

#[cfg(unix)]
fn vector(name: &str) -> Vec<u8> {
    let dir = Path::new(aft_base::test_support::manifest_dir())
        .join("src/subc/fixtures/cingulate-tool-permission-v1/vectors");
    let bytes = std::fs::read(dir.join(name)).unwrap();
    // Each vector must be listed in Cingulate's SHA256SUMS with this hash.
    let sums = std::fs::read_to_string(dir.join("SHA256SUMS")).unwrap();
    let expected = sums
        .lines()
        .find_map(|line| {
            let (hash, file) = line.split_once("  ")?;
            (file == name).then_some(hash)
        })
        .unwrap_or_else(|| panic!("{name} is not in SHA256SUMS"));
    use sha2::Digest;
    let actual: String = sha2::Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(actual, expected, "{name} differs from Cingulate's manifest");
    bytes
}

#[cfg(unix)]
fn vector_json(name: &str) -> Value {
    serde_json::from_slice(&vector(name)).unwrap()
}

#[cfg(unix)]
#[test]
fn consent_vectors_requests_encode_byte_for_byte() {
    let open = request_params(
        "call-1",
        "read",
        "read",
        "/tmp/file",
        "Inspect file",
        "hash",
        "/tmp/file",
        Some("not_held"),
    );
    for name in ["worker-open-request.json", "replay-request.json"] {
        assert_eq!(
            encode("consent.request", &open).unwrap(),
            vector(name),
            "{name}"
        );
    }
    for (name, id) in [
        ("await-pending-request.json", "acc_2"),
        ("await-settled-request.json", "acc_1"),
    ] {
        assert_eq!(
            encode(
                "consent.await",
                &json!({"elicitation_id": id, "timeout_ms": 0})
            )
            .unwrap(),
            vector(name),
            "{name}"
        );
    }
    assert_eq!(
        encode("consent.withdraw", &json!({"elicitation_id": "acc_2"})).unwrap(),
        vector("withdrawn-request.json")
    );
}

#[cfg(unix)]
#[test]
fn consent_vectors_replies_decode() {
    for name in ["worker-open-reply.json", "replay-reply.json"] {
        let result = decode_result(&vector(name)).unwrap();
        assert_eq!(decode_elicitation_id(&result).unwrap(), "acc_1", "{name}");
    }
    assert_eq!(
        decode_record(&decode_result(&vector("await-pending-reply.json")).unwrap()).unwrap(),
        Settlement::Pending
    );
    assert_eq!(
        decode_record(&decode_result(&vector("await-settled-reply.json")).unwrap()).unwrap(),
        Settlement::Allow {
            scope: true,
            by_user: true
        }
    );
    assert_eq!(
        decode_record(&decode_result(&vector("withdrawn-reply.json")).unwrap()).unwrap(),
        Settlement::Refused("access_withdrawn".into())
    );
    // The head relay's replies embed the ask record, which is still pending
    // in both.
    for name in ["head-not-held-reply.json", "escalated-reply.json"] {
        let result = decode_result(&vector(name)).unwrap();
        assert_eq!(
            decode_record(&result["elicitation"]).unwrap(),
            Settlement::Pending,
            "{name}"
        );
    }
    // The requests these replies answer are the head relay's, not AFT's.
    for name in ["head-not-held-request.json", "escalated-request.json"] {
        assert_eq!(vector_json(name)["method"], "consent.answer", "{name}");
    }
}

#[cfg(unix)]
#[test]
fn consent_vectors_settled_allow_without_answered_by_is_the_head() {
    let mut record = decode_result(&vector("await-settled-reply.json")).unwrap();
    record.as_object_mut().unwrap().remove("answered_by");
    record["outcome"] = json!("allow_once");
    assert_eq!(
        decode_record(&record).unwrap(),
        Settlement::Allow {
            scope: false,
            by_user: false
        }
    );
    record["outcome"] = json!("deny");
    record["note"] = json!("not this one");
    assert_eq!(
        decode_record(&record).unwrap(),
        Settlement::Deny {
            note: Some("not this one".into())
        }
    );
    record["state"] = json!("refused:access_head_gone");
    record["outcome"] = json!("access_head_gone");
    assert_eq!(
        decode_record(&record).unwrap(),
        Settlement::Refused("access_head_gone".into())
    );
    // Shapes outside the contract are refused: a record without a state, an
    // id under another key, and a reply without the `result` envelope.
    assert!(decode_record(&json!({"outcome": "allow_once"})).is_err());
    assert!(decode_elicitation_id(&json!({"id": "acc_1"})).is_err());
    assert!(decode_result(br#"{"elicitation_id":"acc_1"}"#).is_err());
}

#[cfg(all(test, unix))]
#[path = "consent_scope_stamp_vector_tests.rs"]
mod scope_stamp_vectors;

include!("consent_worker_jail_tests.rs");

#[cfg(unix)]
static RERUN_STARTED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static RERUN_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Reads normally, except that an approved rerun (one carrying `allow_once`
/// approvals) waits until its job is cancelled, and records whether it was.
#[cfg(unix)]
fn blocking_rerun_dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    if let AskRoute::Consent { once, .. } = aft_engine::access_policy::current_ask_route() {
        if !once.is_empty() {
            RERUN_STARTED.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !aft_engine::executor::current_job_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            RERUN_CANCELLED.store(
                aft_engine::executor::current_job_cancelled(),
                Ordering::SeqCst,
            );
            return Response::error(&request.id, "request_cancelled", "rerun stopped");
        }
    }
    read_dispatch(request, ctx)
}

#[cfg(unix)]
async fn start_blocked_rerun(f: &Fixture, corr: u64) -> mpsc::Receiver<WriterFrame> {
    RERUN_STARTED.store(false, Ordering::SeqCst);
    RERUN_CANCELLED.store(false, Ordering::SeqCst);
    set_hold_budget_for_test(Some(Duration::from_secs(8)));
    let replies = f
        .send_with(
            &f.worker,
            &f.head_root.join("shared.txt"),
            corr,
            blocking_rerun_dispatch,
        )
        .await;
    let fake = Arc::clone(&f.fake);
    wait_for(|| !fake.calls("consent.request").is_empty()).await;
    let call_key = fake.calls("consent.request")[0]["call_key"]
        .as_str()
        .unwrap()
        .to_string();
    f.fake.answer(
        &call_key,
        json!({"state": "settled", "outcome": "allow_once", "answered_by": "head"}),
    );
    wait_for(|| RERUN_STARTED.load(Ordering::SeqCst)).await;
    replies
}

#[cfg(unix)]
#[tokio::test]
async fn consent_cancel_reaches_the_approved_rerun() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let _replies = start_blocked_rerun(&f, 7).await;
    // The rerun is the call's active job: a Cancel for the call stops it.
    assert!(cancel_active_tool_call(&f.active, &f.executor, route_key(41, 1), 7, "test").is_some());
    wait_for(|| RERUN_CANCELLED.load(Ordering::SeqCst)).await;
}

#[cfg(unix)]
#[tokio::test]
async fn consent_route_close_reaches_the_approved_rerun() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let _replies = start_blocked_rerun(&f, 7).await;
    note_route_closed(route_key(41, 1));
    wait_for(|| RERUN_CANCELLED.load(Ordering::SeqCst)).await;
    wait_for(|| f.asks().is_empty()).await;
}

#[cfg(unix)]
static ELICITED_RERUN_STARTED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static ELICITED_RERUN_DONE: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static ELICITED_RERUN_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Writes normally, except that a write approved by reverse elicitation (one
/// carrying `once` approvals) first waits up to five seconds for its job to
/// be cancelled. It records whether it was, and writes only if it was not.
#[cfg(unix)]
fn blocking_elicited_write(request: RawRequest, ctx: &AppContext) -> Response {
    if let AskRoute::Elicitation { once } = aft_engine::access_policy::current_ask_route() {
        if !once.is_empty() {
            ELICITED_RERUN_STARTED.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !aft_engine::executor::current_job_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let cancelled = aft_engine::executor::current_job_cancelled();
            ELICITED_RERUN_CANCELLED.store(cancelled, Ordering::SeqCst);
            let response = if cancelled {
                Response::error(&request.id, "request_cancelled", "rerun stopped")
            } else {
                aft_tools::commands::write::handle_write(&request, ctx)
            };
            ELICITED_RERUN_DONE.store(true, Ordering::SeqCst);
            return response;
        }
    }
    aft_tools::commands::write::handle_write(&request, ctx)
}

/// An untrusted consumer that approves an outside write by reverse
/// elicitation and then closes its route while the approved write is running
/// gets the write stopped: the job is cancelled, the file is unchanged, and
/// the call is no longer tracked for a later reply.
#[cfg(unix)]
#[tokio::test]
async fn standalone_route_close_cancels_the_approved_rerun() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    ELICITED_RERUN_STARTED.store(false, Ordering::SeqCst);
    ELICITED_RERUN_DONE.store(false, Ordering::SeqCst);
    ELICITED_RERUN_CANCELLED.store(false, Ordering::SeqCst);
    let f = fixture(FakeCingulate::up());
    let corr = 9_100_003;
    let target = f.head_root.join("shared.txt");
    let before = std::fs::read_to_string(&target).unwrap();
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    inner.role = tool_provider::RouteRole::Legacy;
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &route,
            "write",
            json!({"path": target, "content": "approved outside write"}),
            corr,
            blocking_elicited_write,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(standalone::reply(&writer, &allow_frame(&ask)));
    wait_for(|| ELICITED_RERUN_STARTED.load(Ordering::SeqCst)).await;
    note_route_closed(route_key(41, 1));
    wait_for(|| ELICITED_RERUN_DONE.load(Ordering::SeqCst)).await;
    assert!(
        ELICITED_RERUN_CANCELLED.load(Ordering::SeqCst),
        "closing the route must cancel the approved write"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        before,
        "the approved write must not land after the route closed"
    );
    wait_for(|| !active_tool_call_is_registered(&f.active, route_key(41, 1), corr)).await;
    f.connection_cancel.cancel();
}

/// Set for a run of this test program from an app folder.
#[cfg(unix)]
const LISTED_NAME: &str = "AFT_TEST_LISTED_NAME";

/// System Settings lists an app under its own name, which the card must say.
#[cfg(target_os = "macos")]
#[test]
fn macos_permission_card_names_the_app_that_aft_runs_from() {
    use aft_base::pinned_executable::app_fixture::{build_app_fixture, APP_FIXTURE_PROGRAM};
    let deploy = tempfile::tempdir().unwrap();
    let app = build_app_fixture(&std::env::current_exe().unwrap(), deploy.path(), "1");
    let module = module_path!().split_once("::").unwrap().1;
    let output = std::process::Command::new(app.join(APP_FIXTURE_PROGRAM))
        .arg("--exact")
        .arg(format!(
            "{module}::macos_permission_cards_deduplicate_and_withdraw_on_readable_probe"
        ))
        .env(LISTED_NAME, "Code Tools")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[cfg(unix)]
#[tokio::test]
async fn macos_permission_cards_deduplicate_and_withdraw_on_readable_probe() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let folder = f.dir.path().join("protected");
    let observation = |readable| aft_base::bounded_io::PermissionObservation {
        folder: folder.clone(),
        readable,
    };
    let db = f.ctx.db().unwrap();
    macos_permissions(Arc::clone(&db), f.head.clone(), vec![observation(false)])
        .await
        .unwrap();
    macos_permissions(Arc::clone(&db), f.worker.clone(), vec![observation(false)])
        .await
        .unwrap();
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["kind"], "macos_permission");
    assert_eq!(requests[0]["folder"], json!(folder));
    let program = std::env::var(LISTED_NAME).unwrap_or_else(|_| "ck-aft".into());
    assert_eq!(requests[0]["program"], program);
    let steps = requests[0]["steps"].as_str().unwrap();
    assert_eq!(
        steps,
        format!("In System Settings → Privacy & Security → Files and Folders, allow {program} to access this folder. Then try again.")
    );
    assert!(f.fake.calls("consent.await").is_empty());
    assert!(f.fake.calls("consent.withdraw").is_empty());
    // A readable-again observation withdraws the existing card, even when a
    // different scope created it: the macOS permission covers the same folder.
    macos_permissions(Arc::clone(&db), f.worker.clone(), vec![observation(true)])
        .await
        .unwrap();
    assert_eq!(f.fake.calls("consent.withdraw").len(), 1);
    let count: i64 = db
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM macos_permission_cards", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    macos_permissions(db, f.head.clone(), vec![observation(false)])
        .await
        .unwrap();
    assert_eq!(
        f.fake.calls("consent.request").len(),
        2,
        "a later denial creates a new card after withdrawal"
    );
}

// macOS permission cards exist only on Unix hosts, and the fake Cingulate checks
// folders as POSIX absolute paths, so these card tests do not run on Windows.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn macos_permissions_db_contention_does_not_block_runtime_polling() {
    #[derive(Clone, Copy, Debug)]
    enum Stage {
        Read,
        RefusalDelete,
        Update,
        WithdrawalDelete,
    }

    struct LockBeforeWrite {
        stage: Stage,
        fake: Arc<FakeCingulate>,
        acquire: std::sync::mpsc::Sender<()>,
        acquired: StdMutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        waiting: StdMutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    impl ConsentTransport for LockBeforeWrite {
        fn call(&self, call: ConsentCall) -> ConsentFuture {
            let expected = if matches!(self.stage, Stage::WithdrawalDelete) {
                "consent.withdraw"
            } else {
                "consent.request"
            };
            assert_eq!(call.method, expected);
            let response = if matches!(self.stage, Stage::RefusalDelete) {
                Err(fake_refusal("access_macos_only", "macOS is required"))
            } else {
                self.fake
                    .reply(call.method, &call.params)
                    .map(Option::unwrap)
            };
            self.acquire.send(()).unwrap();
            let acquired = self.acquired.lock().unwrap().take().unwrap();
            let waiting = self.waiting.lock().unwrap().take().unwrap();
            Box::pin(async move {
                acquired.await.unwrap();
                waiting.send(()).unwrap();
                response
            })
        }
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    for stage in [
        Stage::Read,
        Stage::RefusalDelete,
        Stage::Update,
        Stage::WithdrawalDelete,
    ] {
        let f = fixture(FakeCingulate::up());
        let db = f.ctx.db().unwrap();
        let folder = f.dir.path().join("protected");
        if matches!(stage, Stage::WithdrawalDelete) {
            macos_permissions(
                Arc::clone(&db),
                f.head.clone(),
                vec![aft_base::bounded_io::PermissionObservation {
                    folder: folder.clone(),
                    readable: false,
                }],
            )
            .await
            .unwrap();
        }
        let (acquire, requested) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (locked, acquired) = tokio::sync::oneshot::channel();
        let holder_db = Arc::clone(&db);
        let holder = std::thread::spawn(move || {
            requested.recv_timeout(Duration::from_secs(30)).unwrap();
            let _guard = holder_db.lock().unwrap();
            locked.send(()).unwrap();
            // Bound a runtime-blocking regression even when its timer cannot run.
            released.recv_timeout(Duration::from_secs(30)).is_ok()
        });
        let waiting = if matches!(stage, Stage::Read) {
            acquire.send(()).unwrap();
            acquired.await.unwrap();
            None
        } else {
            let (waiting, started) = tokio::sync::oneshot::channel();
            install_test_transport(Some(Arc::new(LockBeforeWrite {
                stage,
                fake: Arc::clone(&f.fake),
                acquire,
                acquired: StdMutex::new(Some(acquired)),
                waiting: StdMutex::new(Some(waiting)),
            })));
            Some(started)
        };
        let start = Instant::now();
        let mut permission = tokio::spawn(macos_permissions(
            Arc::clone(&db),
            f.head.clone(),
            vec![aft_base::bounded_io::PermissionObservation {
                folder,
                readable: matches!(stage, Stage::WithdrawalDelete),
            }],
        ));
        if let Some(waiting) = waiting {
            tokio::time::timeout(Duration::from_secs(30), waiting)
                .await
                .expect("permission transport reached the database write")
                .unwrap();
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(50)) => {},
            result = &mut permission => panic!("permission finished while db was held ({stage:?}): {result:?}"),
        }
        let _ = release.send(());
        assert!(
            holder.join().unwrap(),
            "runtime did not release the lock holder in time ({stage:?})"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "runtime stopped polling while waiting for the database ({stage:?})"
        );
        let result = permission.await.unwrap();
        if matches!(stage, Stage::RefusalDelete) {
            assert!(
                matches!(result, Err(ConsentError::Refused { code, message }) if code == "access_macos_only" && message == "macOS is required")
            );
        } else {
            result.unwrap();
        }
        let ids = db
            .lock()
            .unwrap()
            .prepare("SELECT elicitation_id FROM macos_permission_cards")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        if matches!(stage, Stage::Read | Stage::Update) {
            assert_eq!(ids, vec!["acc_1"]);
            assert_eq!(f.fake.calls("consent.request").len(), 1);
            assert!(f.fake.calls("consent.withdraw").is_empty());
        } else {
            assert!(ids.is_empty());
            if matches!(stage, Stage::WithdrawalDelete) {
                assert_eq!(f.fake.calls("consent.request").len(), 1);
                assert_eq!(f.fake.calls("consent.withdraw").len(), 1);
            }
        }
        assert!(f.fake.calls("consent.await").is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn macos_permission_startup_db_contention_does_not_block_runtime_polling() {
    use tokio::sync::oneshot;
    use tokio::time::{sleep, timeout_at, Instant};

    struct LockBeforeDelete {
        acquire: std::sync::mpsc::Sender<()>,
        acquired: StdMutex<Option<oneshot::Receiver<()>>>,
        deleting: StdMutex<Option<oneshot::Sender<Instant>>>,
    }
    impl ConsentTransport for LockBeforeDelete {
        fn call(&self, call: ConsentCall) -> ConsentFuture {
            assert_eq!(call.method, "consent.withdraw");
            self.acquire.send(()).unwrap();
            let acquired = self.acquired.lock().unwrap().take().unwrap();
            let deleting = self.deleting.lock().unwrap().take().unwrap();
            Box::pin(async move {
                acquired.await.unwrap();
                // Start measuring only once cleanup can proceed to the contended DELETE.
                deleting.send(Instant::now()).unwrap();
                Ok(json!({}))
            })
        }
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    for before_delete in [false, true] {
        let stage = if before_delete { "delete" } else { "read" };
        let f = fixture(FakeCingulate::up());
        let db = f.ctx.db().unwrap();
        db.lock().unwrap().execute(
            "INSERT INTO macos_permission_cards(folder,program,call_key,selector,project_root,session,elicitation_id)
             VALUES ('folder','program','key',?1,'/root','session','id')",
            [serde_json::to_string(&selector(f.head.scope.as_ref().unwrap())).unwrap()],
        ).unwrap();
        let (acquire, requested) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (locked, acquired) = oneshot::channel();
        let holder_db = Arc::clone(&db);
        let deadline = Instant::now() + Duration::from_secs(30);
        let holder = std::thread::spawn(move || {
            requested
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("cleanup test did not ask the holder to lock the database");
            let _guard = holder_db.lock().unwrap();
            locked.send(()).unwrap();
            // A blocking regression can stall Tokio's timer; release from this thread anyway.
            released
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_ok()
        });
        let deleting = if before_delete {
            let (deleting, started) = oneshot::channel();
            install_test_transport(Some(Arc::new(LockBeforeDelete {
                acquire,
                acquired: StdMutex::new(Some(acquired)),
                deleting: StdMutex::new(Some(deleting)),
            })));
            Some(started)
        } else {
            acquire.send(()).unwrap();
            timeout_at(deadline, acquired)
                .await
                .expect("database holder did not acquire the lock before the read")
                .unwrap();
            None
        };
        let start = Instant::now();
        let mut cleanup = tokio::spawn(withdraw_macos_permission_cards(Arc::clone(&db)));
        let start = if let Some(deleting) = deleting {
            timeout_at(deadline, deleting)
                .await
                .expect("cleanup did not reach the contended delete")
                .unwrap()
        } else {
            start
        };
        tokio::select! {
            _ = sleep(Duration::from_millis(50)) => {},
            result = &mut cleanup => panic!("cleanup finished during the contended {stage}: {result:?}"),
        }
        let elapsed = start.elapsed();
        assert!(
            release.send(()).is_ok(),
            "runtime did not release the database holder in time ({stage})"
        );
        // Joining a live holder here could block the thread that must poll cleanup.
        timeout_at(deadline, async {
            while !holder.is_finished() {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("database holder did not exit in time ({stage})"));
        assert!(
            holder.join().unwrap(),
            "database holder timed out during the contended {stage}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "runtime stopped polling during the contended {stage}"
        );
        assert_eq!(
            timeout_at(deadline, cleanup)
                .await
                .unwrap_or_else(|_| panic!(
                    "cleanup did not finish after releasing the database ({stage})"
                ))
                .unwrap()
                .unwrap(),
            1
        );
        assert_eq!(
            db.lock()
                .unwrap()
                .query_row("SELECT count(*) FROM macos_permission_cards", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}


#[cfg(unix)]
struct StartupMacosWithdrawal {
    fake: Arc<FakeCingulate>,
    failed_id: String,
    /// A card whose filing scope has ended: the daemon refuses its route.
    gone_id: Option<String>,
    calls: StdMutex<Vec<Value>>,
}

#[cfg(unix)]
impl ConsentTransport for StartupMacosWithdrawal {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        assert_eq!(call.method, "consent.withdraw");
        self.calls.lock().unwrap().push(call.params.clone());
        if call.params["elicitation_id"] == self.failed_id {
            Box::pin(async {
                Err(ConsentError::Unavailable(
                    "injected withdrawal failure".into(),
                ))
            })
        } else if self
            .gone_id
            .as_ref()
            .is_some_and(|id| call.params["elicitation_id"] == *id)
        {
            Box::pin(async {
                Err(ConsentError::ScopeGone(
                    "route.open failed: scope_not_live".into(),
                ))
            })
        } else {
            SharedFake(Arc::clone(&self.fake)).call(call)
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn macos_permission_startup_withdraws_ids_deletes_unpublished_and_keeps_failed_rows() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let db = f.ctx.db().unwrap();
    let failed = f.dir.path().join("failed");
    let observations = [f.dir.path().join("withdrawn"), failed.clone()]
        .into_iter()
        .map(|folder| aft_base::bounded_io::PermissionObservation {
            folder,
            readable: false,
        })
        .collect();
    macos_permissions(Arc::clone(&db), f.head.clone(), observations)
        .await
        .unwrap();
    let failed_id: String = {
        let conn = db.lock().unwrap();
        conn.execute("INSERT INTO macos_permission_cards SELECT 'unpublished',program,call_key,'invalid unused scope',project_root,session,NULL FROM macos_permission_cards LIMIT 1", []).unwrap();
        conn.query_row(
            "SELECT elicitation_id FROM macos_permission_cards WHERE folder=?1",
            [failed.to_string_lossy().as_ref()],
            |row| row.get(0),
        )
        .unwrap()
    };
    let transport = Arc::new(StartupMacosWithdrawal {
        fake: Arc::clone(&f.fake),
        failed_id: failed_id.clone(),
        gone_id: None,
        calls: StdMutex::default(),
    });
    install_test_transport(Some(transport.clone()));
    assert_eq!(
        withdraw_macos_permission_cards(Arc::clone(&db))
            .await
            .unwrap(),
        1
    );
    let calls = transport.calls.lock().unwrap();
    assert_eq!(
        calls.len(),
        2,
        "unpublished rows must not cause a consent call"
    );
    assert!(calls.iter().any(|call| call["elicitation_id"] == failed_id));
    let remaining = db
        .lock()
        .unwrap()
        .prepare("SELECT folder FROM macos_permission_cards")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(remaining, vec![failed.to_string_lossy().into_owned()]);
    assert_eq!(
        f.fake.calls("consent.request").len(),
        2,
        "startup does not file replacement cards"
    );
}

/// A card filed by a session that has since ended can't be withdrawn under its
/// scope; Cingulate settles it, so startup drops the record instead of
/// retrying it at every start.
#[cfg(unix)]
#[tokio::test]
async fn macos_permission_startup_drops_cards_whose_scope_ended() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let db = f.ctx.db().unwrap();
    let gone = f.dir.path().join("gone");
    let failed = f.dir.path().join("failed");
    let observations = [gone.clone(), failed.clone()]
        .into_iter()
        .map(|folder| aft_base::bounded_io::PermissionObservation {
            folder,
            readable: false,
        })
        .collect();
    macos_permissions(Arc::clone(&db), f.head.clone(), observations)
        .await
        .unwrap();
    let id_of = |folder: &std::path::Path| -> String {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT elicitation_id FROM macos_permission_cards WHERE folder=?1",
                [folder.to_string_lossy().as_ref()],
                |row| row.get(0),
            )
            .unwrap()
    };
    let transport = Arc::new(StartupMacosWithdrawal {
        fake: Arc::clone(&f.fake),
        failed_id: id_of(&failed),
        gone_id: Some(id_of(&gone)),
        calls: StdMutex::default(),
    });
    install_test_transport(Some(transport.clone()));
    assert_eq!(
        withdraw_macos_permission_cards(Arc::clone(&db))
            .await
            .unwrap(),
        0,
        "a card left to Cingulate is not counted as withdrawn"
    );
    assert_eq!(transport.calls.lock().unwrap().len(), 2);
    let remaining = db
        .lock()
        .unwrap()
        .prepare("SELECT folder FROM macos_permission_cards")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        remaining,
        vec![failed.to_string_lossy().into_owned()],
        "the ended scope's card is dropped; an unreachable Cingulate keeps its row for the next start"
    );
    install_test_transport(None);
}

#[cfg(unix)]
#[tokio::test]
async fn macos_allowed_read_eperm_returns_named_denial_and_updates_one_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"full-access"}}),
        &f.head,
        &f.ctx,
    )
    .unwrap();
    let folder = aft_base::policy_path::policy_path(&f.dir.path().join("protected"));
    std::fs::create_dir(&folder).unwrap();
    let target = folder.join("file.txt");
    std::fs::write(&target, "protected bytes").unwrap();
    let probe = aft_base::bounded_io::tests::deny_macos_directory(&folder);
    for corr in [7, 8] {
        let reply = f.read(&f.worker, &target, corr).await;
        assert_eq!(code(&reply), "macos_permission_denied", "{reply}");
        assert!(!text(&reply).contains("protected bytes"));
    }
    wait_for(|| f.fake.calls("consent.request").len() == 1).await;
    assert_eq!(
        f.fake.calls("consent.request")[0]["kind"],
        "macos_permission"
    );
    assert!(f.fake.calls("consent.await").is_empty());
    probe.allow();
    let reply = f.read(&f.worker, &target, 9).await;
    assert!(text(&reply).contains("protected bytes"), "{reply}");
    wait_for(|| f.fake.calls("consent.withdraw").len() == 1).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_walk_skips_protected_descendants_with_named_gap_and_no_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"full-access"}}),
        &f.head,
        &f.ctx,
    )
    .unwrap();
    let root = f.ctx.config().project_root.clone().unwrap();
    let protected = root.join("protected");
    std::fs::create_dir(&protected).unwrap();
    std::fs::write(root.join("readable.rs"), "fn needle() {}\n").unwrap();
    std::fs::write(protected.join("hidden.rs"), "fn needle() {}\n").unwrap();
    let _probe = aft_base::bounded_io::tests::deny_macos_directory(&protected);
    let expected = format!(
        "macOS did not let AFT read 1 folder under {}, so the result skips it: protected.",
        root.display()
    );
    for (index, (tool, arguments, dispatch)) in [
        (
            "glob",
            json!({"path":".","pattern":"**/*.rs"}),
            glob_dispatch as DispatchFn,
        ),
        (
            "grep",
            json!({"path":root,"pattern":"needle"}),
            grep_dispatch as DispatchFn,
        ),
        (
            "search",
            json!({"path":root,"pattern":"needle"}),
            aft_search_dispatch as DispatchFn,
        ),
        (
            "outline",
            json!({"target":root}),
            scope_dispatch as DispatchFn,
        ),
        (
            "outline",
            json!({"target":root,"files":true}),
            scope_dispatch as DispatchFn,
        ),
        (
            "search",
            json!({"path":root,"query":"needle"}),
            aft_search_dispatch as DispatchFn,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if arguments.get("query").is_some() {
            f.ctx.update_config(|config| {
                config.cache_unavailable = Some("injected unavailable index storage".into())
            });
        }
        let expected = if index == 0 {
            "macOS did not let AFT read 1 folder under ., so the result skips it: protected."
                .to_string()
        } else {
            expected.clone()
        };
        let reply = f
            .checkout_tool(&f.worker, tool, arguments, 70 + index as u64, dispatch)
            .await;
        assert!(code(&reply).is_empty(), "{tool}: {reply}");
        assert!(reply.get("code").is_none(), "{tool}: {reply}");
        assert_eq!(
            reply["structuredContent"]["complete"], false,
            "{tool}: {reply}"
        );
        let output = text(&reply);
        assert!(output.contains("readable.rs"), "{tool}: {reply}");
        assert!(!output.contains("hidden.rs"), "{tool}: {reply}");
        assert_eq!(output.matches(&expected).count(), 1, "{tool}: {reply}");
    }
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(f.fake.calls("consent.await").is_empty());
    let cards: usize = f
        .ctx
        .db()
        .unwrap()
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM macos_permission_cards", [], |row| {
            aft_base::private_storage::sqlite_integer::read_usize(row, 0)
        })
        .unwrap();
    assert_eq!(cards, 0);
}

#[cfg(unix)]
#[test]
fn consent_vectors_macos_requests_match_closed_decoder() {
    let params = macos_request_params(
        "/protected",
        "Terminal",
        "Open System Settings, Privacy & Security, Files and Folders",
    );
    for name in ["macos-open-request.json", "macos-repeat-request.json"] {
        assert_eq!(
            encode("consent.request", &params).unwrap(),
            vector(name),
            "{name}"
        );
        assert!(matches!(
            FakeAccessRequest::decode(&vector_json(name)["params"]),
            Ok(FakeAccessRequest::MacosPermission { .. })
        ));
    }
    for field in ["call_key", "options", "unknown"] {
        let mut invalid = params.clone();
        invalid[field] = json!("unexpected");
        assert!(
            matches!(FakeAccessRequest::decode(&invalid), Err(ConsentError::Refused { code, .. }) if code == "elicitation_invalid_request"),
            "{invalid}"
        );
    }
    for (field, value) in [
        ("folder", json!("relative")),
        ("folder", json!("/with\0nul")),
        ("program", json!(" ")),
        ("steps", json!(" ")),
        ("steps", Value::Null),
    ] {
        let mut invalid = params.clone();
        invalid[field] = value;
        assert!(
            matches!(FakeAccessRequest::decode(&invalid), Err(ConsentError::Refused { code, .. }) if code == "elicitation_invalid_request"),
            "{invalid}"
        );
    }
}

#[cfg(unix)]
#[test]
fn consent_vectors_macos_phone_card_is_informational() {
    let record = decode_result(&vector("phone-macos-reply.json")).unwrap();
    assert_eq!(record["kind"], "macos_permission");
    assert_eq!(record["options"], json!([]));
    assert_eq!(record["elicitationId"], "acc_3");
    assert!(
        matches!(decode_record(&record), Err(ConsentError::Refused { code, .. }) if code == "access_informational")
    );
}

#[cfg(unix)]
#[test]
fn macos_fake_closed_decoder_deduplicates_and_refuses_await() {
    let fake = FakeCingulate::up();
    let first = fake
        .reply(
            "consent.request",
            &vector_json("macos-open-request.json")["params"],
        )
        .unwrap()
        .unwrap();
    let repeat = fake
        .reply(
            "consent.request",
            &vector_json("macos-repeat-request.json")["params"],
        )
        .unwrap()
        .unwrap();
    assert_eq!(first, repeat);
    let id = decode_elicitation_id(&first).unwrap();
    assert!(
        matches!(fake.reply("consent.await", &json!({"elicitation_id":id,"timeout_ms":0})), Err(ConsentError::Refused { code, .. }) if code == "access_informational")
    );
    let mut unknown = vector_json("macos-open-request.json")["params"].clone();
    unknown["call_key"] = json!("forbidden");
    assert!(
        matches!(fake.reply("consent.request", &unknown), Err(ConsentError::Refused { code, .. }) if code == "elicitation_invalid_request")
    );
    fake.reply("consent.withdraw", &json!({"elicitation_id":id}))
        .unwrap();
    let reopened = fake
        .reply(
            "consent.request",
            &vector_json("macos-open-request.json")["params"],
        )
        .unwrap()
        .unwrap();
    assert_ne!(first, reopened);
}

#[cfg(unix)]
#[tokio::test]
async fn macos_platform_refusal_is_named_and_drops_unpublished_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.fake.state.lock().unwrap().macos = false;
    let db = f.ctx.db().unwrap();
    let error = macos_permissions(
        Arc::clone(&db),
        f.head.clone(),
        vec![aft_base::bounded_io::PermissionObservation {
            folder: f.dir.path().join("protected"),
            readable: false,
        }],
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ConsentError::Refused { code, .. } if code == "access_macos_only"));
    assert!(f.fake.calls("consent.await").is_empty());
    let count: i64 = db
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM macos_permission_cards", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[cfg(unix)]
struct BlockedMacosCard {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[cfg(unix)]
impl ConsentTransport for BlockedMacosCard {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            assert_eq!(
                call.method, "consent.request",
                "an informational card must never be awaited"
            );
            assert!(matches!(
                FakeAccessRequest::decode(&call.params)?,
                FakeAccessRequest::MacosPermission { .. }
            ));
            started.notify_one();
            release.notified().await;
            Err(fake_refusal(
                "access_macos_only",
                "the service is not running on macOS",
            ))
        })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn macos_blocked_or_refused_card_does_not_block_or_replace_tool_denial() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"full-access"}}),
        &f.head,
        &f.ctx,
    )
    .unwrap();
    let folder = aft_base::policy_path::policy_path(&f.dir.path().join("protected"));
    std::fs::create_dir(&folder).unwrap();
    let target = folder.join("file.txt");
    std::fs::write(&target, "protected bytes").unwrap();
    let _probe = aft_base::bounded_io::tests::deny_macos_directory(&folder);
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    install_test_transport(Some(Arc::new(BlockedMacosCard {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    })));
    let reply = f.read(&f.worker, &target, 7).await;
    assert_eq!(code(&reply), "macos_permission_denied", "{reply}");
    assert!(!text(&reply).contains("protected bytes"));
    tokio::time::timeout(Duration::from_secs(30), started.notified())
        .await
        .expect("card request starts independently of the completed tool call");
    let db = f.ctx.db().unwrap();
    let count = || {
        db.lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM macos_permission_cards", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(
        count(),
        1,
        "the tool already replied while the card request is blocked"
    );
    release.notify_one();
    wait_for(|| count() == 0).await;
    assert_eq!(code(&reply), "macos_permission_denied");
}

#[tokio::test]
async fn consent_pending_messages_pin_worker_and_head_recipients() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Ask
    });
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let target = aft_base::policy_path::policy_path(&f.dir.path().join("elsewhere.txt"));
    let worker = f.read(&f.worker, &target, 71).await;
    assert_eq!(code(&worker), "access_pending", "{worker}");
    assert_eq!(worker["structuredContent"]["message"], format!(
        "Waiting for permission to read {}. The request has gone to your head. End your turn now; you will be resumed with the answer, and then you should run this same call again.",
        target.display()
    ));
    let head = f.read(&f.head, &target, 72).await;
    assert_eq!(code(&head), "access_pending", "{head}");
    assert_eq!(head["structuredContent"]["message"], format!(
        "Waiting for permission to read {}. The request has gone to the user. End your turn now; you will be resumed with the answer, and then you should run this same call again.",
        target.display()
    ));
}

async fn assert_unrepresentable_paths_send_nothing(paths: Vec<PathBuf>) {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    #[cfg(windows)]
    {
        assert!(f
            .head_root
            .starts_with(aft_base::policy_path::policy_path(f.dir.path())));
        let db = f.ctx.db().unwrap();
        assert_eq!(
            aft_engine::db::access_grants::mode(
                &db.lock().unwrap(),
                &access_grants::scope_key(&f.head),
                aft_base::config::OutsideProject::Allow
            )
            .unwrap(),
            aft_engine::access_policy::ApprovalMode::Ask
        );
    }
    for (index, path) in paths.into_iter().enumerate() {
        let grant = AccessGrant {
            path: path.clone(),
            kind: aft_engine::access_policy::GrantKind::File,
            operation: AccessOperation::Read,
        };
        let first = Response::error_with_data(
            "unrepresentable",
            aft_engine::access_policy::ACCESS_ASK_REQUIRED,
            "test access check asks",
            json!({"ask":grant}),
        );
        let call = HeldCall {
            reply_deadline: Instant::now() + Duration::from_secs(5),
            identity: f.worker.clone(),
            tool: "read".into(),
            arguments: json!({"filePath":path}),
            request_id: "unrepresentable".into(),
            executor: Arc::clone(&f.executor),
            route: RouteChannel {
                channel: 41,
                epoch: 1,
            },
            corr: 100 + index as u64,
            active: Arc::clone(&f.active),
            connection_cancel: f.connection_cancel.clone(),
            drain: drain::ModuleDrainWindow::default(),
            ledger_key: None,
            shell_claim: None,
        };
        let (response, _) = run_with_consent(call, (first, String::new()), |_, _| async {
            panic!("an unrepresentable consent path must never execute");
        })
        .await
        .unwrap();
        assert_eq!(response.data["code"], "access_not_placed");
        assert_eq!(response.data["reason"], "consent_path_unrepresentable");
        assert_eq!(
            response.data["message"],
            format!(
                "Outside access denied: the request for permission to read {} could not be placed.",
                path.display()
            )
        );
    }
    for method in ["consent.request", "consent.await", "consent.withdraw"] {
        assert!(f.fake.calls(method).is_empty(), "{method} must not be sent");
    }
    assert!(f.asks().is_empty());
    assert!(f.worker_grants().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn consent_unrepresentable_drive_and_unc_paths_fail_closed_without_traffic() {
    assert_unrepresentable_paths_send_nothing(vec![
        PathBuf::from(r"C:\outside\file.txt"),
        PathBuf::from(r"\\server\share\file.txt"),
    ])
    .await;
}

/// Drive and network paths can be asked for; these forms can't.
#[cfg(windows)]
#[tokio::test]
async fn consent_unrepresentable_windows_paths_fail_closed_without_traffic() {
    assert_unrepresentable_paths_send_nothing(
        [
            r"outside\file.txt",
            r"\outside\file.txt",
            "/outside/file.txt",
            "C:",
            "C:file.txt",
            r"\\server",
            r"\\.\C:\file.txt",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\file.txt",
            r"\\?\Volume{1234}\file.txt",
            r"C:\outside\file.txt:stream",
            "C:\\outside\\file\0.txt",
        ]
        .map(PathBuf::from)
        .to_vec(),
    )
    .await;
}

include!("consent_settlement_lock_test.rs");

/// The head stops holding the asked path while its policy is being resolved
/// for a head's allow answer. The answer must be judged by the head's new
/// policy: declined as no longer held, the ask discarded and no grant stored
/// for the worker, after resolving the changed policy again.
#[tokio::test]
async fn consent_head_revocation_during_resolution_is_judged_by_the_new_policy() {
    use access_grants::unlocked_hook::Point;
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let directory = f.dir.path().join("delegated");
    std::fs::create_dir(&directory).unwrap();
    let target = directory.join("elsewhere.txt");
    std::fs::write(&target, "unheld contents").unwrap();
    let head_grant = AccessGrant {
        path: aft_base::policy_path::policy_path(&directory),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    let db = f.ctx.db().unwrap();
    aft_engine::db::access_grants::insert(
        &db.lock().unwrap(),
        &access_grants::scope_key(&f.head),
        &head_grant,
    )
    .unwrap();
    let grant = AccessGrant {
        path: aft_base::policy_path::policy_path(&target),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let Prep::Ask(prep) = prepare(
        &db,
        &f.ctx,
        &f.worker,
        "read",
        &json!({"path":target}),
        &grant,
        &grant,
        None,
        false,
    )
    .unwrap() else {
        panic!("expected a fresh ask");
    };
    // The head holds the path when the ask is prepared.
    assert_eq!(prep.request["head_policy"], "allow", "{}", prep.request);

    let resolves = std::rc::Rc::new(std::cell::Cell::new(0));
    let hook = {
        let (resolves, db) = (resolves.clone(), db.clone());
        let (key, path) = (access_grants::scope_key(&f.head), head_grant.path.clone());
        access_grants::unlocked_hook::install(move |point| {
            if point != Point::Resolve {
                return;
            }
            resolves.set(resolves.get() + 1);
            if resolves.get() == 1 {
                let revoked =
                    aft_engine::db::access_grants::revoke(&db.lock().unwrap(), &key, &path)
                        .unwrap();
                assert_eq!(revoked, 1);
            }
        })
    };
    let applied = apply_allow(
        &db,
        &f.ctx,
        &f.worker,
        &prep.key,
        &prep.call_key,
        &asks::new_holder(),
        &prep.grant,
        None,
        true,
        false,
    )
    .unwrap();
    drop(hook);
    assert!(
        matches!(applied, Applied::HeadNotHeld),
        "the answer was judged by the stale head policy"
    );
    assert!(resolves.get() >= 2, "the changed policy was resolved again");
    assert!(f.worker_grants().is_empty(), "no worker grant is recorded");
    assert!(f.asks().is_empty(), "the declined ask is discarded");
}

const CONSENT_ROUTE_TEST_TIMEOUT: Duration = Duration::from_millis(100);

#[tokio::test]
async fn consent_completed_and_failed_calls_close_scoped_routes() {
    let daemon =
        aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Daemon::start(1, false);
    let transport = authenticated_consent_transport(&daemon).await;
    // Keep the connection alive so the daemon can observe Goodbye even after
    // the timeout evicts the consumer from the transport.
    let _consumer = transport.consumer.lock().await.clone().unwrap();
    let call = |method, timeout| ConsentCall {
        timeout,
        ..transport_consent_call("worker", method)
    };
    let send = |method| transport.clone().send(call(method, Duration::from_secs(30)));
    assert_eq!(
        send("consent.request").await.unwrap(),
        json!({"ok":true})
    );
    wait_consent_counts(&daemon, |counts| counts.closes() >= 1).await;
    assert!(matches!(
        send("consent.test_error").await,
        Err(ConsentError::Refused { .. })
    ));
    wait_consent_counts(&daemon, |counts| counts.closes() >= 2).await;

    // The short deadline also applies to opening the route. Wait until the
    // daemon receives the request before letting virtual time elapse, so this
    // exercises cleanup of an established route rather than an open timeout.
    tokio::time::pause();
    let pending = tokio::spawn(
        transport
            .clone()
            .send(call("consent.test_timeout", CONSENT_ROUTE_TEST_TIMEOUT)),
    );
    wait_consent_counts(&daemon, |counts| counts.queries() == 1).await;
    tokio::time::advance(CONSENT_ROUTE_TEST_TIMEOUT).await;
    tokio::time::resume();
    let result = pending.await.unwrap();
    assert!(
        matches!(&result, Err(ConsentError::Unavailable(message)) if message.contains("timed out at its deadline")),
        "expected an application request timeout, got {result:?}"
    );
    wait_consent_counts(&daemon, |counts| counts.closes() >= 3).await;
    let (opens, closes, active) = {
        let counts = daemon.counts().0.lock().unwrap();
        (counts.opens(), counts.closes(), counts.active())
    };
    assert_eq!((opens, closes, active), (3, 3, 0));
    assert!(transport.routes.lock().unwrap().is_empty());
    daemon.finish();
}

#[tokio::test]
async fn consent_open_timeout_closes_a_late_accepted_route() {
    let call = ConsentCall {
        timeout: CONSENT_ROUTE_TEST_TIMEOUT,
        ..transport_consent_call("late-open-worker", "consent.test_timeout")
    };
    let daemon = aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Daemon::with_held_consent_open(
        serde_json::to_value(&call.scope).unwrap(),
    );
    let transport = authenticated_consent_transport(&daemon).await;
    // Keep the connection alive after the failed call forgets its consumer so
    // the test can distinguish an explicit Goodbye from socket teardown.
    let _consumer = transport.consumer.lock().await.clone().unwrap();
    tokio::time::pause();
    let pending = tokio::spawn(transport.clone().send(call));
    wait_consent_counts(&daemon, |counts| counts.opens() == 1).await;
    tokio::time::advance(CONSENT_ROUTE_TEST_TIMEOUT).await;
    tokio::time::resume();
    let result = pending.await.unwrap();
    assert!(
        // The open and its reply have the same deadline, and either can end first.
        matches!(&result, Err(ConsentError::Unavailable(message)) if message.contains("deadline")),
        "expected a route.open timeout, got {result:?}"
    );
    assert!(transport.routes.lock().unwrap().is_empty());

    // The acceptance can arrive after the call returns. It must still be
    // closed by the SDK, and no application request should have been sent.
    daemon.release_consent_open();
    wait_consent_counts(&daemon, |counts| counts.closes() == 1).await;
    let queries = daemon.counts().0.lock().unwrap().queries();
    assert_eq!(queries, 0);
    daemon.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_cancelled_call_releases_route_after_last_overlapping_call() {
    let daemon =
        aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Daemon::start(1, false);
    let consumer = Arc::new(
        subc_client_rs::SubcConsumer::connect(
            &daemon.path(),
            subc_client_rs::ConsumerOptions::default(),
        )
        .await
        .unwrap(),
    );
    let transport = Arc::new(SubcConsentTransport::new(daemon.path().clone()));
    *transport.consumer.lock().await = Some(consumer);
    let call = ConsentCall {
        scope: selector(&stamp("worker", "worker", Some("head"))),
        project_root: PathBuf::from("/project"),
        session: "consent-overlap".into(),
        method: "consent.test_timeout",
        params: json!({}),
        timeout: Duration::from_secs(5),
    };
    let first = tokio::spawn(transport.clone().send(call.clone()));
    let second = tokio::spawn(transport.clone().send(call));
    {
        let (counts, _) = daemon
            .counts()
            .1
            .wait_timeout_while(
                daemon.counts().0.lock().unwrap(),
                Duration::from_secs(30),
                |counts| counts.queries() < 2,
            )
            .unwrap();
        assert_eq!(counts.queries(), 2);
        assert_eq!(
            counts.opens(),
            1,
            "overlapping calls should lease the SDK's cached route"
        );
    }
    first.abort();
    let _ = first.await;
    // A completed sibling must not close the route of the still-held await.
    let sibling = ConsentCall {
        scope: selector(&stamp("worker", "worker", Some("head"))),
        project_root: PathBuf::from("/project"),
        session: "consent-overlap".into(),
        method: "consent.withdraw",
        params: json!({}),
        timeout: Duration::from_secs(1),
    };
    transport.clone().send(sibling).await.unwrap();
    assert_eq!(daemon.counts().0.lock().unwrap().active(), 1);

    assert_eq!(transport.routes.lock().unwrap().len(), 1);
    assert!(!second.is_finished());
    second.abort();
    let _ = second.await;
    daemon.wait_closed();
    assert_eq!(daemon.counts().0.lock().unwrap().closes(), 1);
    daemon.finish();
}

fn transport_consent_call(worker: &str, method: &'static str) -> ConsentCall {
    ConsentCall {
        scope: selector(&stamp(worker, "worker", Some("head"))),
        project_root: PathBuf::from("/project"),
        session: "consent-isolation".into(),
        method,
        params: json!({}),
        timeout: Duration::from_secs(10),
    }
}

async fn authenticated_consent_transport(
    daemon: &aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Daemon,
) -> Arc<SubcConsentTransport> {
    let consumer = subc_client_rs::SubcConsumer::connect(
        &daemon.path(),
        subc_client_rs::ConsumerOptions::default(),
    )
    .await
    .unwrap();
    let transport = Arc::new(SubcConsentTransport::new(daemon.path().clone()));
    *transport.consumer.lock().await = Some(Arc::new(consumer));
    transport
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_real_transport_applies_receipt_before_releasing_lease() {
    let daemon =
        aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Daemon::start(1, false);
    let transport = authenticated_consent_transport(&daemon).await;
    let call = transport_consent_call("receipt-worker", "consent.await");
    let bind = subc_protocol::BindIdentity::new("aft-consent", call.session.clone());
    let route =
        transport.route_identity(ConsentRouteKey::new(&bind, &call.scope, &call.project_root));
    let state = Arc::clone(&route.state);
    let observed = Arc::new(AtomicBool::new(false));
    let received = Arc::clone(&observed);
    let reply = transport
        .clone()
        .send_with_receipt(
            call,
            Some(Box::new(move |record| {
                Box::pin(async move {
                    // Inspect the production lease, not a stand-in's cleanup ordering.
                    // release_route removes it before closing the scoped daemon handle.
                    assert_eq!(
                        state.leases.lock().unwrap().len(),
                        1,
                        "receipt must precede route release"
                    );
                    received.store(true, Ordering::SeqCst);
                    Ok(record)
                })
            })),
        )
        .await
        .unwrap();
    assert_eq!(reply, json!({"ok":true}));
    assert!(observed.load(Ordering::SeqCst));
    assert!(route.state.leases.lock().unwrap().is_empty());
    drop(route);
    daemon.wait_closed();
    assert!(transport.routes.lock().unwrap().is_empty());
    daemon.finish();
}

async fn wait_consent_counts(
    daemon: &aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Daemon,
    ready: impl Fn(&aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Counts) -> bool
        + Send
        + 'static,
) {
    let counts = daemon.counts().clone();
    // A real-time condvar wait lets the fake daemon run on its own thread
    // without auto-advancing any paused Tokio deadlines on the client.
    let reached = tokio::task::spawn_blocking(move || {
        let (counter, signal) = &*counts;
        let (counts, _) = signal
            .wait_timeout_while(
                counter
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                Duration::from_secs(30),
                |counts| !ready(counts),
            )
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ready(&counts)
    })
    .await
    .unwrap();
    assert!(
        reached,
        "expected consent traffic did not reach the daemon"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_held_open_does_not_block_another_scope_open_and_close() {
    let held_call = transport_consent_call("worker-a", "consent.request");
    let daemon = aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Daemon::with_held_consent_open(
        serde_json::to_value(&held_call.scope).unwrap(),
    );
    let transport = authenticated_consent_transport(&daemon).await;
    let held = tokio::spawn(transport.clone().send(held_call));
    wait_consent_counts(&daemon, |counts| counts.opens() == 1).await;

    let other = tokio::time::timeout(
        Duration::from_secs(30),
        transport
            .clone()
            .send(transport_consent_call("worker-b", "consent.request")),
    )
    .await;
    // Keep the open reply gated until the independent call has finished and
    // its Goodbye has reached the daemon, not merely until it has an answer.
    assert!(other.is_ok(), "another scope stalled behind the held open");
    assert_eq!(other.unwrap().unwrap(), json!({"ok":true}));
    wait_consent_counts(&daemon, |counts| counts.closes() == 1).await;
    assert!(!held.is_finished(), "the route.open reply was not held");
    assert_eq!(daemon.counts().0.lock().unwrap().opens(), 2);
    assert_eq!(daemon.counts().0.lock().unwrap().active(), 1);

    daemon.release_consent_open();
    assert_eq!(held.await.unwrap().unwrap(), json!({"ok":true}));
    daemon.wait_closed();
    assert_eq!(daemon.counts().0.lock().unwrap().closes(), 2);
    assert!(transport.routes.lock().unwrap().is_empty());
    daemon.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_answered_call_returns_while_another_scope_open_is_held() {
    let held_call = transport_consent_call("worker-a", "consent.request");
    let daemon = aft_engine::test_bridge::search_misc::synapse_embed::route_tests::Daemon::with_held_consent_open(
        serde_json::to_value(&held_call.scope).unwrap(),
    );
    let transport = authenticated_consent_transport(&daemon).await;
    let answered = tokio::spawn(
        transport
            .clone()
            .send(transport_consent_call("worker-b", "consent.test_held")),
    );
    wait_consent_counts(&daemon, |counts| counts.queries() == 1).await;
    let held = tokio::spawn(transport.clone().send(held_call));
    wait_consent_counts(&daemon, |counts| counts.opens() == 2).await;
    daemon.release_replies();

    let result = tokio::time::timeout(Duration::from_secs(30), answered)
        .await
        .expect("an answered call could not release its route behind another scope's open");
    assert_eq!(result.unwrap().unwrap(), json!({"ok":true}));
    wait_consent_counts(&daemon, |counts| counts.closes() == 1).await;
    assert!(!held.is_finished(), "the route.open reply was not held");
    assert_eq!(daemon.counts().0.lock().unwrap().active(), 1);

    daemon.release_consent_open();
    held.await.unwrap().unwrap();
    daemon.wait_closed();
    assert_eq!(daemon.counts().0.lock().unwrap().closes(), 2);
    assert!(transport.routes.lock().unwrap().is_empty());
    daemon.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn scratch_read_worker_route_skips_cingulate_only_for_own_task() {
    use aft_base::protocol::BgTaskStatus;
    use aft_engine::bash_background::persistence::{
        create_task_layout, write_task_at, PersistedTask,
    };

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(50)));
    let storage = f.ctx.config().storage_dir.clone().unwrap();
    let mut roots = Vec::new();
    for (session, id) in [
        ("worker", "bash-0123456789abcdef"),
        ("other-session", "bash-fedcba9876543210"),
    ] {
        // Allocate the bundle through the locked production path so the
        // session directory is non-empty before the detached persisted-task
        // GC from the first replay can see it. A bare task_paths + write_task
        // leaves an empty session directory that the sweep can rmdir between
        // creation and the first file write.
        let task = create_task_layout(&storage, session, id).unwrap();
        let paths = &task.paths;
        let mut metadata = PersistedTask::starting(
            id.into(),
            session.into(),
            "echo scratch".into(),
            f.worker.project_root.clone(),
            Some(f.worker.project_root.clone()),
            None,
            false,
            false,
        );
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        write_task_at(&task, &metadata).unwrap();
        std::fs::write(&paths.stdout, "task output\n").unwrap();
        std::fs::write(&paths.stderr, "").unwrap();
        std::fs::write(&paths.exit, "0\n").unwrap();
        f.ctx
            .bash_background()
            .replay_session(&storage, session)
            .unwrap();
        let scratch = f
            .dir
            .path()
            .canonicalize()
            .unwrap()
            .join(format!(".sandbox-tmp-{session}"));
        std::fs::create_dir(&scratch).unwrap();
        std::fs::write(scratch.join("scratch.rs"), "fn scratch_marker() {}\n").unwrap();
        f.ctx
            .bash_background()
            .task_for_test(id)
            .unwrap()
            .lock_state()
            .unwrap()
            .metadata_mut()
            .sandbox_temp_dir = Some(scratch.clone());
        roots.push(scratch);
    }
    let own = f.read(&f.worker, &roots[0].join("scratch.rs"), 701).await;
    assert!(text(&own).contains("scratch_marker"), "{own}");
    for (name, args) in [
        (
            "grep",
            json!({"path": roots[0], "pattern": "scratch_marker"}),
        ),
        ("glob", json!({"path": roots[0], "pattern": "*.rs"})),
    ] {
        let own = f.tool(name, args, 702).await;
        assert!(text(&own).contains("scratch.rs"), "{name}: {own}");
    }
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(f.asks().is_empty());
    let foreign = f.read(&f.worker, &roots[1].join("scratch.rs"), 703).await;
    assert_eq!(code(&foreign), "access_pending", "{foreign}");
    for (name, args) in [
        (
            "grep",
            json!({"path": roots[1], "pattern": "scratch_marker"}),
        ),
        ("glob", json!({"path": roots[1], "pattern": "*.rs"})),
    ] {
        let foreign = f.tool(name, args, 704).await;
        assert_eq!(code(&foreign), "access_pending", "{name}: {foreign}");
    }
    assert_eq!(f.fake.calls("consent.request").len(), 3);
    let write = f
        .tool(
            "write",
            json!({"filePath": roots[0].join("scratch.rs"), "content": "overwrite"}),
            705,
        )
        .await;
    assert_eq!(code(&write), "access_pending", "{write}");
    assert_eq!(
        std::fs::read_to_string(roots[0].join("scratch.rs")).unwrap(),
        "fn scratch_marker() {}\n"
    );
}

fn worker_filesystem_root(f: &Fixture) -> &Path {
    f.head_root.ancestors().last().unwrap()
}

fn assert_worker_outside_read_denied(f: &Fixture, reply: &Value) {
    assert_eq!(code(reply), "access_pending", "{reply}");
    assert_eq!(f.fake.calls("consent.request").len(), 1);
}

#[tokio::test]
async fn consent_worker_glob_suggests_existing_checkout_path_without_asking() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let checkout = f.ctx.config().project_root.clone().unwrap();
    let name = format!(
        "worker-path-{}",
        f.dir.path().file_name().unwrap().to_string_lossy()
    );
    let requested = worker_filesystem_root(&f).join(&name);
    let counterpart = checkout.join(&name);
    assert!(std::fs::symlink_metadata(&requested).is_err());
    std::fs::create_dir_all(&counterpart).unwrap();
    std::fs::write(counterpart.join("match.rs"), "fn match_here() {}\n").unwrap();

    let reply = f
        .checkout_tool(
            &f.worker,
            "glob",
            json!({"pattern": "*.rs", "path": requested}),
            7,
            glob_dispatch,
        )
        .await;

    assert_eq!(code(&reply), "path_not_found_did_you_mean", "{reply}");
    assert!(!text(&reply).contains(r"\\?\"), "{reply}");
    assert_eq!(
        text(&reply),
        format!(
            "path not found: {}; did you mean {}?",
            requested.display(),
            aft_engine::path_identity::canonicalize_normalized(&counterpart).display()
        )
    );
    assert!(f.fake.calls("consent.request").is_empty());
}

#[path = "consent_suffix_tests.rs"]
mod suffix;
use suffix::{build_suffix_inventory, suffix_fixture, worker_suffix_file};

#[cfg(unix)]
#[tokio::test]
async fn consent_worker_read_family_suggests_unique_indexed_suffix_without_asking() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = suffix_fixture();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let counterpart = worker_suffix_file(&f, "crates/broca-session-loop/src/run.rs");
    build_suffix_inventory(&f);
    let requested = f.dir.path().join("broca-session-loop/src/run.rs");
    for (index, (name, arguments)) in [
        ("outline", json!({"target": requested})),
        (
            "zoom",
            json!({"batch": [{"target": requested, "symbols": "suffix_marker"}]}),
        ),
        (
            "grep",
            json!({"path": requested, "pattern": "suffix_marker"}),
        ),
        ("glob", json!({"path": requested, "pattern": "*.rs"})),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = f.tool(name, arguments, 7 + index as u64).await;
        let (reply_code, message) = if name == "zoom" {
            let response = &reply["structuredContent"]["targets"][0]["response"];
            (
                response["code"].as_str().unwrap(),
                response["message"].as_str().unwrap().to_owned(),
            )
        } else {
            (code(&reply), text(&reply))
        };
        assert_eq!(reply_code, "path_not_found_did_you_mean", "{name}: {reply}");
        assert_eq!(
            message,
            format!(
                "path not found: {}; did you mean {}?",
                requested.display(),
                counterpart.display()
            ),
            "{name}: {reply}"
        );
    }
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(f.asks().is_empty());
}

#[path = "consent_missing_path_tests.rs"]
mod missing_path;

#[tokio::test]
async fn consent_worker_dotdot_and_symlink_escapes_are_not_suggested() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let checkout = f.ctx.config().project_root.clone().unwrap();
    let name = format!(
        "escaped-worker-path-{}",
        f.dir.path().file_name().unwrap().to_string_lossy()
    );
    let outside = checkout.parent().unwrap().join(&name);
    std::fs::write(&outside, "outside the checkout\n").unwrap();
    let requested = worker_filesystem_root(&f).join("..").join(&name);
    let normalized_requested = worker_filesystem_root(&f).join(&name);
    assert!(std::fs::symlink_metadata(&normalized_requested).is_err());

    let dotdot_reply = f.read(&f.worker, &requested, 7).await;
    assert_eq!(code(&dotdot_reply), "not_found", "{dotdot_reply}");
    assert!(!text(&dotdot_reply).contains("did you mean"));
    assert!(f.fake.calls("consent.request").is_empty());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link_name = format!(
            "worker-path-link-{}",
            f.dir.path().file_name().unwrap().to_string_lossy()
        );
        symlink(&outside, checkout.join(&link_name)).unwrap();
        let symlink_reply = f.read(&f.worker, &Path::new("/").join(link_name), 8).await;
        assert_eq!(code(&symlink_reply), "not_found", "{symlink_reply}");
        assert!(!text(&symlink_reply).contains("did you mean"));
        assert!(f.fake.calls("consent.request").is_empty());
    }
}

#[tokio::test]
async fn consent_worker_searches_of_filesystem_root_refuse_without_asking() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let checkout = f.ctx.config().project_root.clone().unwrap();
    let expected = format!("use your checkout instead: {}", checkout.display());
    let cases: [(&str, Value, DispatchFn); 4] = [
        (
            "glob",
            json!({"pattern": "*.rs", "path": "/"}),
            glob_dispatch,
        ),
        (
            "grep",
            json!({"pattern": "needle", "path": "/"}),
            grep_dispatch,
        ),
        (
            "search",
            json!({"query": "needle", "path": "/"}),
            aft_search_dispatch,
        ),
        (
            "ast_search",
            json!({"pattern": "console.log($MSG)", "lang": "javascript", "paths": ["/"]}),
            ast_search_dispatch,
        ),
    ];

    for (index, (name, arguments, dispatch)) in cases.into_iter().enumerate() {
        let reply = f
            .checkout_tool(&f.worker, name, arguments, 7 + index as u64, dispatch)
            .await;
        assert_eq!(code(&reply), "worker_root_search", "{name}: {reply}");
        assert_eq!(
            reply["structuredContent"]["message"].as_str().unwrap_or(""),
            expected,
            "{name}: {reply}"
        );
    }
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn consent_stamped_head_search_of_filesystem_root_keeps_todays_behavior() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    // The general fixture explicitly selects ask mode. This case checks the
    // full-access head's exemption from worker-only search guidance.
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"full-access"}}),
        &f.head,
        &f.ctx,
    )
    .unwrap();

    let reply = f
        .checkout_tool(
            &f.head,
            "search",
            json!({"query": "needle", "path": "/"}),
            7,
            head_root_search_preflight,
        )
        .await;

    assert_eq!(reply["structuredContent"]["success"], true, "{reply}");
    assert!(f.fake.calls("consent.request").is_empty());
}

/// Removes per-call test overrides when a test ends.
struct CallOverrides(u64);
impl Drop for CallOverrides {
    fn drop(&mut self) {
        aft_subc::testing::PLAIN_RUN_IO_BUDGET_FOR_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
        standalone::APPROVAL_WAIT_FOR_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

fn allow_frame(ask: &WriterFrame) -> Frame {
    Frame::build_with_version(
        ask.header.ver,
        FrameType::Response,
        ask.header.flags,
        41,
        1,
        ask.header.corr,
        serde_json::to_vec(&json!({"decision":"allow"})).unwrap(),
    )
    .unwrap()
}

/// A consumer that answers after the first run's I/O budget has run out, but
/// well within the caller's reply deadline, gets the approved work done: the
/// approved run has its own, renewed I/O budget.
#[tokio::test]
async fn standalone_late_approval_reruns_with_a_renewed_io_budget() {
    fn read_with_production_cap(request: RawRequest, ctx: &AppContext) -> Response {
        let budget = aft_base::bounded_io::current().expect("tool job has a budget");
        assert_eq!(budget.access_budget_for_test(), aft_base::bounded_io::IO_BUDGET);
        read_dispatch(request, ctx)
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture_with_executor(
        FakeCingulate::up(),
        fixture_dir(),
        Arc::new(Executor::with_config(
            aft_engine::executor::ExecutorConfig {
                pool_size: 2,
                read_cap: 1,
                actor_cap: 1,
                ..aft_engine::executor::ExecutorConfig::default()
            },
        )),
    )
    .with_production_os_access_cap();
    let corr = 9_100_001;
    let _overrides = CallOverrides(corr);
    aft_subc::testing::PLAIN_RUN_IO_BUDGET_FOR_TEST
        .lock()
        .unwrap()
        .insert(corr, Duration::from_millis(1_500));
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    inner.role = tool_provider::RouteRole::Legacy;
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &route,
            "read",
            json!({"path": f.head_root.join("shared.txt")}),
            corr,
            read_with_production_cap,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    // Answer only after the first run's whole I/O budget has passed.
    tokio::time::sleep(Duration::from_millis(3_000)).await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = f.executor.submit_async(
        route.root.clone(),
        Lane::PureRead,
        "approval-queue-blocker".to_string(),
        Box::new(move |_| {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(15));
            Response::success("approval-queue-blocker", json!({}))
        }),
    );
    started_rx.await.unwrap();
    let approved_at = Instant::now();
    assert!(standalone::reply(&writer, &allow_frame(&ask)));
    wait_for(|| {
        f.executor
            .try_dispatch_liveness_snapshot()
            .is_some_and(|snapshot| snapshot.interactive.queued > 0)
    })
    .await;
    // The approved run must retain its full 1500ms I/O allowance even after
    // spending twice that long queued behind another read for the same project.
    tokio::time::sleep(Duration::from_millis(3_000)).await;
    let admitted_after = Instant::now();
    release_tx.send(()).unwrap();
    blocker.await.unwrap();
    let result = standalone_reply(&mut replies).await;
    assert_eq!(result["isError"], false, "{result}");
    assert!(text(&result).contains("head-owned contents"), "{result}");
    let renewed = *standalone::RERUN_BUDGETS_FOR_TEST
        .lock()
        .unwrap()
        .last()
        .expect("the approved run was given a budget");
    assert!(
        renewed > admitted_after + Duration::from_millis(1_000),
        "approval at {approved_at:?}, admission after {admitted_after:?}, deadline {renewed:?}"
    );
    f.connection_cancel.cancel();
}

/// When the consumer does not answer within the time the reply budget allows,
/// the call ends with the typed `access_pending` outcome a consent hold gives,
/// nothing runs, and a late answer is not accepted.
#[tokio::test]
async fn standalone_unanswered_approval_ends_with_access_pending() {
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    fn counted_read(request: RawRequest, ctx: &AppContext) -> Response {
        RUNS.fetch_add(1, Ordering::SeqCst);
        read_dispatch(request, ctx)
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    RUNS.store(0, Ordering::SeqCst);
    let f = fixture(FakeCingulate::up());
    let corr = 9_100_002;
    let _overrides = CallOverrides(corr);
    standalone::APPROVAL_WAIT_FOR_TEST
        .lock()
        .unwrap()
        .insert(corr, Duration::from_millis(300));
    let mut route = identity(&f.worker.project_root, None);
    let inner = Arc::get_mut(&mut route.0).unwrap();
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    inner.role = tool_provider::RouteRole::Legacy;
    let (writer, mut replies) = f
        .send_tool_with_writer(
            &route,
            "read",
            json!({"path": f.head_root.join("shared.txt")}),
            corr,
            counted_read,
        )
        .await;
    let ask = tokio::time::timeout(Duration::from_secs(10), replies.recv())
        .await
        .unwrap()
        .unwrap();
    let result = standalone_reply(&mut replies).await;
    // Untrusted consumers receive errors as text; the outcome is the typed
    // pending answer, not the denial's path error.
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        text(&result).contains("was not answered in time"),
        "{result}"
    );
    assert!(
        !text(&result).contains("outside the project root"),
        "{result}"
    );
    assert!(!standalone::reply(&writer, &allow_frame(&ask)));
    assert_eq!(RUNS.load(Ordering::SeqCst), 1, "nothing ran after the ask");
    f.connection_cancel.cancel();
}

include!("consent_approval_deadline_tests.rs");
#[cfg(unix)]
#[path = "secret_fetch_cancellation_tests.rs"]
mod secret_fetch_cancellation;

#[cfg(test)]
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
#[cfg(test)]
#[cfg(not(windows))]
use aft_engine::test_bridge::bash_remote::BgTaskTestExt as _;
