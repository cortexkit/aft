use super::*;

pub(super) const RUST_CHECK_RUNNING_LEAD: &str = "PARTIAL: Rust wasn't checked for errors";

/// A report with the current Rust check still running has retry guidance.
pub(super) fn names_running_rust_check(text: &str) -> bool {
    text.contains("the checker is still starting") && text.contains("Retry in about")
}

pub(super) fn assert_warming_rust_gap(response: &Value) {
    let text = response["text"].as_str().unwrap();
    assert!(
        text.lines()
            .any(|line| line.starts_with("- Rust errors: ") && names_running_rust_check(line)),
        "{text}"
    );
    assert!(
        response["gaps"].as_array().unwrap().iter().any(|gap| {
            gap["producer"] == "rust"
                && gap["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("still indexing after"))
        }),
        "{response:#}"
    );
}

#[test]
fn unscoped_inspect_names_rust_that_starts_after_its_startup_wait() {
    use aft::commands::inspect::{
        deferred_inspect_test_lock, handle_inspect_with_hang_budget_for_test,
        install_deferred_inspect_body_gate_for_request_for_test,
    };

    const ID: &str = "late-rust-start-before-diagnostics";
    let _gate_lock = deferred_inspect_test_lock();
    let (temp, root, _) = single_crate_fixture(ID);
    let ctx = configured_context(&root);
    let initialize = temp.path().join("release-initialize");
    let _release_on_drop = crate::helpers::ReleaseOnDrop::new(&initialize);
    configure_fake_rust_lsp(&ctx);
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_SERVER_STATUS", "1");
    ctx.lsp().set_extra_env(
        "AFT_FAKE_LSP_INIT_RELEASE_FILE",
        initialize.to_str().unwrap(),
    );

    let (entered_diagnostics, collect) =
        install_deferred_inspect_body_gate_for_request_for_test(&format!("{ID}:diagnostics"));
    let response = thread::scope(|scope| {
        let inspect = scope.spawn(|| {
            handle_inspect_with_hang_budget_for_test(
                &request(json!({"id": ID, "command": "inspect"})),
                &ctx,
                Duration::from_secs(35),
            )
        });
        entered_diagnostics
            .recv_timeout(Duration::from_secs(30))
            .expect("inspect must reach diagnostics while initialize is held");
        {
            let lsp = ctx.lsp();
            assert!(lsp.has_pending_startups());
            assert!(lsp.active_server_keys().is_empty());
        }
        // The startup wait is over, but the detached handshake can still
        // register a warming client before diagnostics takes its snapshot.
        fs::write(&initialize, []).unwrap();
        let status = collect_lsp_notifications(&ctx, "experimental/serverStatus", 1);
        assert_eq!(status[0]["quiescent"], false);
        {
            let lsp = ctx.lsp();
            assert!(lsp
                .active_server_keys()
                .iter()
                .any(|key| key.kind == ServerKind::Rust && lsp.server_is_warming(key)));
        }
        collect.send(()).expect("diagnostics must still be gated");
        serde_json::to_value(inspect.join().unwrap()).unwrap()
    });

    assert_eq!(response["success"], true, "{response:#}");
    assert_eq!(response["complete"], false, "{response:#}");
    assert_warming_rust_gap(&response);
    assert!(!response["text"]
        .as_str()
        .unwrap()
        .contains("Diagnostics: didn't finish this time"));
    let diagnostics = &response["summary"]["diagnostics"];
    assert!(diagnostics["errors"].is_null(), "{response:#}");
    let gaps = diagnostics["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 1, "{response:#}");
    assert_eq!(gaps[0]["kind"], "failed_producer", "{response:#}");
}

/// When `cargo check` is still running at the end of the budget, the Rust files
/// are named as incomplete with that cause first (a slow runner may add a
/// freshness gap after it), not certified from reports lacking compiler errors.
#[test]
fn scoped_blocking_inspect_names_an_unfinished_cargo_check() {
    let (_temp_dir, root, file) = single_crate_fixture("sweep-flycheck-slow");
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    configure_fake_rust_lsp(&ctx);
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_FLYCHECK", "never");
    wait_for_rust_server_startup(&ctx, &file);
    // The fake emits BEGIN during initialization and never emits END in this mode.
    let progress = collect_lsp_notifications(&ctx, "$/progress", 1);
    assert_eq!(progress[0]["token"], "rust-analyzer/flycheck/0");
    assert_eq!(progress[0]["value"]["kind"], "begin");

    let response = scoped_diagnostics_inspect(&ctx, "inspect-sweep-flycheck-slow", "src");

    assert_eq!(response["complete"], false, "response: {response:#}");
    let uncovered = uncovered_files(&response);
    assert_eq!(uncovered.len(), 1, "response: {response:#}");
    assert_eq!(uncovered[0].0, "src/lib.rs");
    assert!(
        uncovered[0].1.starts_with("still checking:"),
        "response: {response:#}"
    );
    let text = response["text"].as_str().expect("rendered text");
    assert!(
        text.starts_with(RUST_CHECK_RUNNING_LEAD) && names_running_rust_check(text),
        "{text}"
    );
}

/// An unscoped inspect makes a whole-project claim, so it too must wait for
/// rust-analyzer's `cargo check`. The fake's check never finishes: the
/// answer names the running check instead of certifying the published
/// reports, and does not call the producer failed.
#[test]
fn unscoped_inspect_names_an_unfinished_cargo_check() {
    let (_temp_dir, root, file) = single_crate_fixture("unscoped-flycheck-slow");
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    // Disable the unrelated configurable scanners. Unscoped inspect still
    // collects Metrics, so prime its file and symbol caches before it runs.
    ctx.update_config(|config| {
        config.inspect.categories = aft::config::InspectCategories {
            diagnostics: true,
            todos: false,
            dead_code: false,
            unused_exports: false,
            duplicates: false,
            cycles: false,
            complexity: false,
        };
    });
    // A scoped Metrics request over the root exercises the same filesystem
    // census and final stat check without spending time on Rust diagnostics.
    // The warmup is not under test, so it runs with a long hang budget rather
    // than the 10 s request budget configured above: under that budget the
    // Metrics scan may wait only half of the 5 s left after the terminal
    // reserve, and a cold scan on a slow hosted Windows runner overran it.
    let warmup = serde_json::to_value(
        aft::commands::inspect::handle_inspect_with_hang_budget_for_test(
            &request(json!({
                "id": "warm-unscoped-flycheck-fixture",
                "command": "inspect",
                "scope": ".",
                "sections": "metrics",
            })),
            &ctx,
            Duration::from_secs(120),
        ),
    )
    .expect("warmup inspect response serializes");
    assert_eq!(warmup["inspect_terminal"], "fresh", "{warmup:#}");
    let metrics = &warmup["summary"]["metrics"];
    assert_eq!(metrics["symbols_complete"], true, "{warmup:#}");
    assert!(
        metrics["symbols_counted_files"].as_u64().unwrap_or(0) > 0,
        "{warmup:#}"
    );
    assert!(
        ctx.wait_for_project_applicability(Duration::from_secs(30)),
        "project applicability walk did not finish"
    );

    configure_fake_rust_lsp(&ctx);
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_FLYCHECK", "never");
    // Leave time between workspace readiness and the first compiler check.
    // An idle analyzer has not yet proved that the workspace compiles.
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_FLYCHECK_BEGIN_DELAY_MS", "500");
    wait_for_rust_server_startup(&ctx, &file);

    let response = inspect_tool_call(
        &ctx,
        json!({
            "id": "inspect-unscoped-flycheck-slow",
            "command": "inspect",
            "sections": "diagnostics",
        }),
    );

    assert_eq!(response["complete"], false, "response: {response:#}");
    let gaps: Vec<&Value> = response["gaps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|gap| gap["producer"] == "rust")
        .collect();
    assert_eq!(gaps.len(), 1, "response: {response:#}");
    assert_eq!(gaps[0]["kind"], "checking_producer", "{response:#}");
    assert!(
        response["summary"]["diagnostics"]["errors"].is_null(),
        "{response:#}"
    );
    let text = response["text"].as_str().expect("rendered text");
    // The unscoped status line must name why Rust diagnostics are unknown.
    assert!(
        text.lines()
            .next()
            .is_some_and(|line| line.starts_with(RUST_CHECK_RUNNING_LEAD)
                && names_running_rust_check(line)
                && line.contains("Retry in about")),
        "{text}"
    );
    assert!(!text.contains("producer rust failed"), "{text}");
    assert!(!text.contains("unknown producer"), "{text}");
    assert!(response["summary"]["diagnostics"]["by_producer"]
        .as_object()
        .expect("producer counts")
        .contains_key("rust"));
}

/// A pending Rust check must not certify diagnostics for the current files.
pub(super) fn reported_check_still_running(response: &Value) -> bool {
    let still_checking = response["gaps"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|gap| gap["kind"] == "checking_producer");
    if still_checking {
        assert_eq!(response["complete"], false, "{response:#}");
        let text = response["text"].as_str().expect("rendered text");
        assert!(
            text.starts_with(RUST_CHECK_RUNNING_LEAD) && names_running_rust_check(text),
            "{text}"
        );
    }
    still_checking
}

pub(super) fn assert_gated_completed_check(response: &Value, expected_errors: u64) {
    let diagnostics = &response["summary"]["diagnostics"];
    assert_eq!(response["complete"], true, "{response:#}");
    assert_eq!(diagnostics["errors"], expected_errors, "{response:#}");
    assert_eq!(diagnostics["coverage"]["authoritative"], 1, "{response:#}");
    assert!(has_saved_compiler_check(diagnostics), "{response:#}");
}

pub(super) fn has_saved_compiler_check(diagnostics: &Value) -> bool {
    diagnostics["notes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|note| note.contains("from the last completed check"))
}

// Let process startup and initialize finish outside inspect's shorter startup
// wait. The analyzer can still be indexing or running its first compiler check.
pub(super) fn wait_for_rust_server_startup(ctx: &AppContext, file: &Path) {
    let config = ctx.config();
    let outcome = crate::test_helpers::settled_lsp(&mut ctx.lsp(), |manager| {
        manager.ensure_server_for_file_detailed(file, &config)
    });
    assert!(
        outcome
            .successful
            .iter()
            .any(|key| key.kind == ServerKind::Rust),
        "rust-analyzer did not start: {outcome:?}"
    );
}

pub(super) fn wait_for_rust_server_quiescence(ctx: &AppContext, file: &Path) {
    wait_for_rust_server_startup(ctx, file);
    let config = ctx.config();
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        {
            let mut lsp = ctx.lsp();
            lsp.drain_events();
            if lsp
                .client_for_file(file, &config)
                .is_some_and(|client| !client.diagnostics_are_provisional())
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "rust-analyzer did not finish indexing {}: {:?}",
                file.display(),
                lsp.recent_server_exit_log_lines()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub(super) fn wait_for_gated_warm_inspect(ctx: &AppContext, expected_errors: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    let pause = Duration::from_millis(50);
    let mut attempts = 0;
    loop {
        attempts += 1;
        let response = scoped_diagnostics_inspect(ctx, "gated-warm", "src");
        // The disk writer is still locked; only the inspect reply can establish
        // that the explicit check has been certified in memory. Leave time for
        // an entire inspect request before issuing a retry.
        if !explicit_check_pending(&response)
            || deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(20) + pause
        {
            eprintln!(
                "gated-warm ({expected_errors} expected errors): {attempts} inspect attempt(s)"
            );
            return response;
        }
        thread::sleep(pause);
    }
}

fn explicit_check_pending(response: &Value) -> bool {
    let Some(gaps) = response["summary"]["diagnostics"]["gaps"].as_array() else {
        return false;
    };
    // On a slow runner the completed check's inputs can also miss the inspect
    // deadline while they are re-verified. That reply names the delay and asks
    // for a retry, exactly like a check that is still running.
    let running = |gap: &Value| {
        gap["kind"] == "checking_producer"
            && gap["producer"] == "rust"
            && (gap["reason"] == "cargo check running for aft_inspect; retry"
                || gap["reason"]
                    == "cargo check for aft_inspect completed, but Rust inputs could not be re-verified before the inspect deadline; retry aft_inspect")
    };
    // A pending check can also leave the file without a current report. Any
    // other gap must fail the test without retrying.
    let allowed = |gap: &Value| {
        running(gap)
            || (gap["kind"] == "uncovered_file"
                && gap["cause"]["producer"] == "rust"
                && gap["cause"]["reason"]
                    == "no diagnostics for the current file content arrived in time; retry aft_inspect")
    };
    // The reply also copies each diagnostics gap to the top-level `gaps`, tagged
    // with its category. Any other top-level gap (for example
    // stat_verification_incomplete) is a separate failure a later reply must not hide.
    let top_level_allowed = response["gaps"].as_array().is_none_or(|top| {
        top.iter()
            .all(|gap| gap["categories"] == json!(["diagnostics"]) && allowed(gap))
    });
    response["complete"] == false
        && gaps.iter().any(running)
        && gaps.iter().all(allowed)
        && top_level_allowed
}

#[test]
fn only_the_named_cargo_delay_is_retried() {
    let running = json!({"kind": "checking_producer", "producer": "rust",
        "reason": "cargo check running for aft_inspect; retry"});
    let mut copied = running.clone();
    copied["categories"] = json!(["diagnostics"]);
    let pending = json!({"complete": false, "gaps": [copied],
        "summary": {"diagnostics": {"gaps": [running]}}});
    assert!(explicit_check_pending(&pending));
    let mut verifying = pending.clone();
    let reason = "cargo check for aft_inspect completed, but Rust inputs could not be re-verified before the inspect deadline; retry aft_inspect";
    verifying["gaps"][0]["reason"] = json!(reason);
    verifying["summary"]["diagnostics"]["gaps"][0]["reason"] = json!(reason);
    assert!(explicit_check_pending(&verifying));
    let mut both = pending.clone();
    both["gaps"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind": "stat_verification_incomplete"}));
    assert!(!explicit_check_pending(&both));
}

/// An analyzer that drops its first check must report unknown at the deadline.
/// The next inspect asks again, and the resulting check counts even if its
/// BEGIN reaches the reader before the sender records the acknowledged input.
#[test]
fn scoped_rust_inspect_reports_an_unstarted_first_check_as_unknown_then_asks_again() {
    let (temp_dir, root, file) = single_crate_fixture("first-check-dropped");
    write_file(
        &root,
        "src/lib.rs",
        "// fake_compile_error\npub fn f() {}\n",
    );
    let ctx = configured_context_with_diagnostics_timeout(&root, 40_000);
    configure_fake_rust_lsp(&ctx);
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_CHECK_ON_SAVE", "0");
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_CHECK_DROP", "load");
    let check_log = temp_dir.path().join("check-log");
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_CHECK_LOG", check_log.to_str().unwrap());
    let trace = aft::lsp::CompletedRustCheckTrace::wait_for_run_flycheck_begin(&root);
    wait_for_rust_server_startup(&ctx, &file);
    // The log marks the fake's decision without draining the quiescence
    // notification that tells inspect to expect the load check.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let checks = checks_asked_for(&check_log);
        if checks == ["load dropped"] {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fake server did not log its dropped load check: {checks:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let first = scoped_diagnostics_inspect(&ctx, "first-check-dropped", "src/lib.rs");
    assert!(
        reported_check_still_running(&first),
        "no check has run, so the result must be unknown:\n{trace}\n{first:#}"
    );

    let retried = scoped_diagnostics_inspect(&ctx, "first-check-retried", "src/lib.rs");
    assert!(
        !reported_check_still_running(&retried),
        "a check that began after runFlycheck was dispatched must count:\n{trace}\n{retried:#}"
    );
    assert!(
        diagnostic_messages_for(&retried, "src/lib.rs")
            .iter()
            .any(|message| message == "fake compile error"),
        "the check asked for again reports the error:\n{trace}\n{retried:#}"
    );
}

/// A cold request can expire before rust-analyzer reports quiescence. Once
/// the relay delivers that status, it delays compiler-check progress and
/// diagnostic reports to exercise the separate wait for the first check.
#[test]
fn scoped_rust_inspect_waits_for_a_late_first_cargo_check_with_real_rust_analyzer() {
    if !crate::helpers::real_rust_analyzer_available(
        "scoped_rust_inspect_waits_for_a_late_first_cargo_check_with_real_rust_analyzer",
    ) {
        return;
    }
    let (_temp_dir, root, _s) = field_removal_crate();
    write_file(
        &root,
        "src/moves.rs",
        "pub fn twice(v: Vec<u8>) -> (Vec<u8>, Vec<u8>) {\n    (v, v)\n}\n",
    );
    write_file(
        &root,
        "src/lib.rs",
        "pub mod moves;\npub mod s;\npub mod user;\n",
    );
    let ctx = configured_context(&root);
    enable_automatic_rust_checks(&ctx);
    let release = root.join("quiescence.release");
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::Rust, fake_server_path());
        lsp.set_extra_env("AFT_FAKE_LSP_PROXY", "rust-analyzer");
        lsp.set_extra_env("AFT_FAKE_LSP_PROXY_CHECK_DELAY_MS", "3000");
        lsp.set_extra_env(
            "AFT_FAKE_LSP_PROXY_QUIESCENCE_RELEASE_FILE",
            release.to_str().unwrap(),
        );
    }

    let cold = scoped_diagnostics_inspect(&ctx, "before-quiescence", "src");
    assert_eq!(cold["inspect_terminal"], "partial", "{cold:#}");
    assert_eq!(cold["complete"], false, "{cold:#}");
    assert!(
        cold["summary"]["diagnostics"]["by_producer"]["rust"]["errors"].is_null(),
        "{cold:#}"
    );
    assert_eq!(
        cold["summary"]["diagnostics"]["coverage"]["authoritative"], 0,
        "{cold:#}"
    );
    assert!(
        cold["gaps"].as_array().unwrap().iter().any(|gap| {
            gap["kind"] == "failed_producer"
                && gap["producer"] == "rust"
                && gap["root"] == "."
                && gap["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with("still indexing after "))
        }),
        "{cold:#}"
    );

    // The first quiescent status depends on the real server indexing the
    // fixture. Give cold Windows runners time to reach the marker without
    // changing either inspect request's deadline.
    let ready = release.with_extension("ready");
    let hang_limit = Duration::from_secs(if cfg!(windows) { 180 } else { 30 });
    let hang_deadline = Instant::now() + hang_limit;
    while !ready.try_exists().unwrap_or_else(|error| {
        panic!(
            "could not check proxy readiness marker {}: {error}",
            ready.display()
        )
    }) {
        if Instant::now() >= hang_deadline {
            let mut lsp = ctx.lsp();
            lsp.drain_events();
            let stderr = lsp
                .client_for_file_default(&root.join("src/lib.rs"))
                .map(|client| client.stderr_tail());
            panic!(
                "timed out after {hang_limit:?} waiting for proxy to hold quiescent status: {}\n\
                 server stderr: {stderr:?}\nserver exits: {:?}",
                ready.display(),
                lsp.recent_server_exit_log_lines(),
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(release, []).unwrap();
    let response = scoped_diagnostics_inspect(&ctx, "late-first-check", "src");
    if reported_check_still_running(&response) {
        return;
    }
    // The moved-value error comes from the compiler, not rust-analyzer's own analysis.
    assert!(
        diagnostic_sources_for(&response, "src/moves.rs")
            .iter()
            .any(|(_, message)| message.contains("moved value")),
        "the compiler error of the late check is missing: {response:#}"
    );
}

/// A check whose status reply after END fails never settled, so it is never
/// saved as a completed check.
#[test]
fn rust_check_without_a_successful_status_reply_is_never_saved() {
    assert_unsuccessful_rust_check_is_not_persisted("AFT_FAKE_LSP_CHECK_BARRIER", "fail");
}

const END_MESSAGE: &str = "AFT_FAKE_LSP_CHECK_END_MESSAGE";
fn assert_unsuccessful_rust_check_is_not_persisted(env: &str, value: &str) {
    crate::helpers::disable_in_process_file_watcher();
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    let records = || {
        fs::read_dir(storage.join("rust-completed-checks"))
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
            })
            .count()
    };
    for (index, result) in [None, Some(value)].into_iter().enumerate() {
        let root = temp.path().join(format!("checkout-{index}"));
        write_file(
            &root,
            "Cargo.toml",
            "[package]\nname = \"saved-fake-check\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(&root, "src/lib.rs", "pub fn f() {}\n");
        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            Config {
                storage_dir: Some(storage.clone()),
                ..Config::default()
            },
        )
        .with_test_checkpoint_store();
        ctx.isolate_cold_build_limiter_for_test(2);
        let response = handle_configure(
            &request(
                json!({"id":"unsuccessful-configure", "command":"configure", "harness":"opencode", "project_root":root,"storage_dir":storage,
            "config":crate::helpers::user_config(json!({"indexes":{"trigram":false,"semantic":false},"inspect":{"diagnostics_timeout_ms":40_000}}))}),
            ),
            &ctx,
        );
        assert!(response.success, "{response:?}");
        configure_fake_rust_lsp(&ctx);
        // Default fake startup is already quiescent; its check therefore begins
        // after workspace load. The warming variant settles only on didOpen,
        // which would leave a second compiler run owed after its first run.
        // The successful control must begin after its freshly created inputs
        // are outside the completed-check timestamp ambiguity window.
        ctx.lsp()
            .set_extra_env("AFT_FAKE_LSP_CHECK_ON_SAVE", "3000");
        if let Some(message) = result {
            ctx.lsp().set_extra_env(env, message);
        }
        let response = scoped_diagnostics_inspect(&ctx, "unsuccessful-check", "src");
        // A cancelled or failed check, or one without a status reply, cannot
        // certify the files, so only the control's inspect reports its error.
        let errors = result.is_none().then_some(1);
        assert_eq!(
            response["summary"]["diagnostics"]["errors"],
            json!(errors),
            "{response:#}"
        );
        if result.is_none() {
            // The production library persists certified checks on a detached
            // writer. Observe the successful control's record before using it
            // as the baseline for the unsuccessful run.
            // A positive wait: it ends as soon as the record appears. Slow
            // hosted Windows runners have taken longer than 5 s to write it.
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while records() == 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(
            records(),
            1,
            "control writes one record, but the {result:?} run must not write another"
        );
    }
}

#[test]
fn cancelled_rust_check_is_never_saved() {
    assert_unsuccessful_rust_check_is_not_persisted(END_MESSAGE, "cancelled");
}

#[test]
fn failed_rust_check_is_never_saved() {
    assert_unsuccessful_rust_check_is_not_persisted(END_MESSAGE, "failed");
}

#[test]
fn scoped_rust_inspect_does_not_certify_a_cancelled_pull_with_a_saved_compiler_check() {
    let (temp, root, _) = single_crate_fixture("cancelled-pull-saved-check");
    let storage = temp.path().join("storage");
    write_file(
        &root,
        "Cargo.lock",
        "version = 4\n[[package]]\nname = \"cancelled-pull-saved-check\"\nversion = \"0.1.0\"\n",
    );
    // Compiler proof rejects inputs written within two seconds of check start
    // to allow for coarse filesystem timestamps.
    thread::sleep(Duration::from_secs(2));
    crate::helpers::disable_in_process_file_watcher();
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config {
            storage_dir: Some(storage.clone()),
            ..Config::default()
        },
    )
    .with_test_checkpoint_store();
    ctx.isolate_cold_build_limiter_for_test(2);
    let configured = handle_configure(
        &request(json!({
            "id": "configure", "command": "configure", "project_root": root,
            "storage_dir": storage, "harness": "opencode",
            "config": crate::helpers::user_config(json!({
                "indexes": { "trigram": false, "semantic": false }
            }))
        })),
        &ctx,
    );
    assert!(configured.success, "{configured:?}");
    configure_fake_rust_lsp(&ctx);
    let trace = aft::lsp::CompletedRustCheckTrace::start(&root);
    {
        let mut lsp = ctx.lsp();
        lsp.set_extra_env("AFT_FAKE_LSP_PULL", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_PULL_CANCEL", "always-with-pending-check");
        // Saved-check validation reruns the tool version probes under a short
        // deadline. Use the fixture's `-vV` response rather than asking rustup
        // to launch a real compiler on a busy runner.
        lsp.set_extra_env("RUSTC", fake_server_path().to_str().unwrap());
        lsp.set_extra_env("AFT_FAKE_CARGO_CHECK", "1");
    }

    let response = scoped_diagnostics_inspect(&ctx, "cancelled-pull-saved-check", "src/lib.rs");
    let diagnostics = &response["summary"]["diagnostics"];
    assert!(
        has_saved_compiler_check(diagnostics),
        "inspect must retain the validated compiler check alongside the cancelled retry: {response:#}\n{trace}"
    );
    assert_eq!(diagnostics["coverage"]["files"], 1, "{response:#}");
    assert_eq!(diagnostics["coverage"]["examined"], 1, "{response:#}");
    assert_eq!(diagnostics["coverage"]["authoritative"], 0, "{response:#}");
    assert_eq!(diagnostics["complete"], false, "{response:#}");
    assert!(
        uncovered_files(&response).iter().any(|(file, reason)| {
            file == "src/lib.rs" && reason.contains("server cancelled the request")
        }),
        "the compiler result must not mask the native pull failure: {response:#}"
    );
    // The saved compiler row is complete evidence from a different source
    // than the cancelled native pull, which still leaves the file uncovered.
    assert!(
        response["details"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item["file"] == "src/lib.rs"
                    && item["source"] == "rustc"
                    && item["message"]
                        .as_str()
                        .is_some_and(|message| message.starts_with("fake compile error"))
                    && item["complete"] == true
            }),
        "the certified compiler row must remain complete without certifying the native report: {response:#}"
    );
}
