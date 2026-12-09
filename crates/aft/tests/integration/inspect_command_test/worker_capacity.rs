use super::super::lsp_manager_test::rust_worker_policy_test_guard;
use super::*;

#[test]
fn rust_worker_inspect_capacity_refusal_is_partial_and_names_cap() {
    let _guard = rust_worker_policy_test_guard();
    let fixtures = (0..2)
        .map(|_| single_crate_fixture("occupied-worker-slot"))
        .collect::<Vec<_>>();
    let mut occupied = Vec::new();
    for (_, _, file) in &fixtures {
        let mut manager = aft::lsp::manager::LspManager::new();
        manager.override_binary(ServerKind::Rust, fake_server_path());
        manager.disable_rust_cargo_for_worker();
        assert_eq!(
            crate::test_helpers::settled_lsp(&mut manager, |startup_manager| startup_manager
                .ensure_server_for_file(file, &Config::default()))
            .len(),
            1
        );
        occupied.push(manager);
    }
    let (_temp, root, _) = single_crate_fixture("refused-worker-slot");
    let ctx = configured_context(&root);
    ctx.lsp()
        .override_binary(ServerKind::Rust, fake_server_path());
    let response = inspect_tool_call(
        &ctx,
        json!({
            "id": "worker-inspect-cap", "command": "inspect", "scope": "src/lib.rs",
            "sections": "diagnostics", "worker_session": true,
        }),
    );
    assert_capacity_gap(&response, "cap=2");
    assert_eq!(ctx.lsp().server_count(), 0);
}

#[test]
fn rust_worker_inspect_capacity_zero_reports_partial_without_spawn() {
    let _guard = rust_worker_policy_test_guard();
    let (_temp, root, _) = single_crate_fixture("worker-disabled-by-cap");
    let ctx = configured_context(&root);
    ctx.update_config(|config| config.lsp_worker_rust_analyzers = 0);
    ctx.lsp()
        .override_binary(ServerKind::Rust, fake_server_path());
    let response = inspect_tool_call(
        &ctx,
        json!({
            "id": "worker-inspect-cap-zero", "command": "inspect", "scope": "src/lib.rs",
            "sections": "diagnostics", "worker_session": true,
        }),
    );
    assert_capacity_gap(&response, "cap=0 reached (current=0)");
    assert_eq!(ctx.lsp().server_count(), 0);
}

fn shared_rust_analyzer_policy(worker_first: bool) {
    let _guard = rust_worker_policy_test_guard();
    let (_temp, root, _) = single_crate_fixture("shared-head-worker");
    let ctx = configured_context(&root);
    ctx.update_config(|config| config.lsp_worker_rust_analyzers = 0);
    ctx.lsp()
        .override_binary(ServerKind::Rust, fake_server_path());

    let inspect = |session, worker| {
        inspect_tool_call(
            &ctx,
            json!({
                "id": session, "session_id": session, "command": "inspect",
                "scope": "src/lib.rs", "sections": "diagnostics", "worker_session": worker,
            }),
        )
    };
    if worker_first {
        let response = inspect("worker", true);
        assert!(response
            .to_string()
            .contains("rust_analyzer_capacity_exhausted"));
        assert_eq!(ctx.lsp().server_count(), 0);
    }
    for (session, worker) in [("head", false), ("worker", true)] {
        let response = inspect(session, worker);
        assert!(
            !ctx.lsp().rust_cargo_disabled_for_worker(),
            "{session} should see head policy after the head's inspect: {response:#}"
        );
        assert_eq!(ctx.lsp().server_count(), 1, "{response:#}");
    }
}

#[test]
fn shared_rust_analyzer_policy_head_first() {
    shared_rust_analyzer_policy(false);
}

#[test]
fn shared_rust_analyzer_policy_worker_first() {
    shared_rust_analyzer_policy(true);
}

#[test]
fn shared_rust_analyzer_policy_head_inspect_reconciles_queued_promotion() {
    let _guard = rust_worker_policy_test_guard();
    let (_temp, root, _) = single_crate_fixture("queued-head-claim");
    let ctx = configured_context(&root);
    ctx.update_config(|config| config.lsp_worker_rust_analyzers = 0);
    ctx.lsp()
        .override_binary(ServerKind::Rust, fake_server_path());
    let worker = inspect_tool_call(
        &ctx,
        json!({
            "id": "worker-before-claim", "command": "inspect", "worker_session": true,
            "scope": "src/lib.rs", "sections": "diagnostics",
        }),
    );
    assert!(worker
        .to_string()
        .contains("rust_analyzer_capacity_exhausted"));

    // Record a head read's claim without running the queued manager work yet.
    let policy = ctx.lsp().rust_worker_policy();
    assert!(policy.claim_head());
    assert!(policy.head_promotion_pending());
    let head = inspect_tool_call(
        &ctx,
        json!({
            "id": "head-after-claim", "command": "inspect", "scope": "src/lib.rs",
            "sections": "diagnostics",
        }),
    );
    assert!(
        !head
            .to_string()
            .contains("rust_analyzer_capacity_exhausted"),
        "{head:#}"
    );
    assert!(!policy.head_promotion_pending());
    assert_eq!(ctx.lsp().server_count(), 1, "{head:#}");
}

#[test]
fn shared_rust_analyzer_policy_head_inspect_waits_for_retiring_worker() {
    let _guard = rust_worker_policy_test_guard();
    let (_temp, root, _) = single_crate_fixture("retiring-worker");
    let ctx = configured_context(&root);
    ctx.update_config(|config| config.lsp_max_servers = 1);
    configure_fake_rust_lsp(&ctx);
    {
        let mut lsp = ctx.lsp();
        lsp.set_extra_env("AFT_FAKE_LSP_PULL", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_FLYCHECK", "100");
        lsp.set_extra_env("AFT_FAKE_LSP_EXIT_DELAY_MS", "900");
    }
    let worker = inspect_tool_call(
        &ctx,
        json!({
            "id": "worker-before-retirement", "command": "inspect", "worker_session": true,
            "scope": "src/lib.rs", "sections": "diagnostics",
        }),
    );
    assert_eq!(ctx.lsp().server_count(), 1, "{worker:#}");
    assert!(ctx.lsp().rust_cargo_disabled_for_worker());
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_EXIT_DELAY_MS", "0");

    let head = scoped_diagnostics_inspect(&ctx, "head-after-retirement", "src/lib.rs");
    assert_eq!(head["inspect_terminal"], "fresh", "{head:#}");
    assert!(uncovered_files(&head).is_empty(), "{head:#}");
    assert!(
        diagnostic_sources_for(&head, "src/lib.rs")
            .contains(&("rustc".to_string(), "flycheck diagnostic".to_string())),
        "{head:#}"
    );
    assert_eq!(ctx.lsp().server_count(), 1);
    assert!(!ctx.lsp().rust_cargo_disabled_for_worker());
}

fn assert_capacity_gap(response: &Value, cap: &str) {
    assert_eq!(response["inspect_terminal"], "partial", "{response:#}");
    let text = response["text"].as_str().unwrap();
    assert!(
        text.lines().any(|line| line
            == "- Rust errors: 1 file; the Rust checker was busy. Retry in about a minute."),
        "{text}"
    );
    assert!(
        response["summary"]["diagnostics"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|gap| [gap["reason"].as_str(), gap["cause"]["reason"].as_str()])
            .flatten()
            .any(|reason| reason.contains("rust_analyzer_capacity_exhausted")
                && reason.contains(cap)),
        "{response:#}"
    );
}
