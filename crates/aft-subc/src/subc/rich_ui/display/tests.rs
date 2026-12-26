use super::*;
use crate::edit::report_file as file;

#[path = "tests/file_page_samples.rs"]
mod file_page_samples;
#[path = "tests/hashline_samples.rs"]
mod hashline_samples;
#[cfg(unix)]
#[path = "tests/read_side_cost.rs"]
mod read_side_cost;
#[cfg(unix)]
#[path = "tests/read_side_samples.rs"]
mod read_side_samples;
#[path = "tests/writer_route.rs"]
mod writer_route;

#[test]
fn display_read_with_no_discovered_server_returns_module_warming() {
    let reader = Principal::Reserved {
        module_id: "reader".into(),
    };
    let error = check_reader(Some(&reader), None).unwrap_err();
    assert_eq!(error.code, "module_warming");
    assert_eq!(error, cortexkit_role_tool_display::not_ready());
}

#[test]
fn display_read_authorizes_only_the_single_attested_display_module() {
    let display = Principal::Reserved {
        module_id: "reader".into(),
    };
    let other = Principal::Reserved {
        module_id: "other".into(),
    };
    assert!(check_reader(Some(&display), Some("reader")).is_ok());
    for (principal, discovered) in [
        (Some(&other), Some("reader")),
        (None, Some("reader")),
        (None, None),
    ] {
        assert_eq!(
            check_reader(principal, discovered).unwrap_err().code,
            cortexkit_role_tool_display::DISPLAY_READ_DENIED
        );
    }
    for principal in [Principal::Unverified, Principal::Direct] {
        for discovered in [Some("reader"), None] {
            assert_eq!(
                check_reader(Some(&principal), discovered).unwrap_err().code,
                cortexkit_role_tool_display::DISPLAY_READ_DENIED
            );
        }
    }
}

#[tokio::test]
async fn display_read_unknown_and_invalid_ids_have_contract_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let writer = test_writer(dir.path().join("aft.db"));
    let reader = Principal::Reserved {
        module_id: "reader".into(),
    };
    assert_eq!(
        read_for_reader(
            &writer,
            Some(&reader),
            Some("reader"),
            json!({"record_id":"missing"}),
            Instant::now(),
            0
        )
        .await
        .unwrap_err()
        .code,
        cortexkit_role_tool_display::DISPLAY_RECORD_UNKNOWN
    );
    for arguments in [
        json!({}),
        json!({"record_id":"bad id"}),
        json!({"record_id":"ok","extra":1}),
    ] {
        let error = read_for_reader(
            &writer,
            Some(&reader),
            Some("reader"),
            arguments,
            Instant::now(),
            0,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, cortexkit_role_tool_display::INVALID_PARAMS);
        assert_eq!(error.detail.unwrap()["field"], "record_id");
    }
}
use crate::bash_background::{persistence::PersistedTask, BgTaskStatus};
use crate::db::call_ledger::Key;
use std::time::Duration;

#[test]
fn pipeline_review_durable_background_displays_do_not_block_new_foreground_capture() {
    TEST_SINK.with(|sink| sink.replace(Some(Vec::new())));
    let registry = Captures::default();
    let (_dir, root) = crate::subc::test_support::test_root("deferred-display-cap");
    let mut route = crate::subc::test_support::route_identity(&root, "deferred-display-cap");
    let data = Arc::get_mut(&mut route.0).unwrap();
    data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
    if let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
        &mut data.spawn_principal
    {
        *principal_id = Some("reserved:broca".into());
    }
    let bash_pin = crate::subc::tool_views::SHIPPED
        .keys()
        .find(|pin| crate::subc::tool_views::has_bash_tail(pin))
        .unwrap();
    for index in 0..64 {
        let name = format!("background-{index}");
        let mut call = subc_protocol::tool_call::ToolCallRequest::new("bash", json!({}));
        call.call_key = Some(name.clone());
        call.schema_pin = Some(bash_pin.clone());
        let ledger = crate::subc::tool_provider::LedgerEdge::key(&route, &name);
        register_in(&registry, &ledger, &route, &call);
        let capture_key = key(&ledger);
        let identity = registry.lock().unwrap()[&capture_key]
            .lock()
            .unwrap()
            .identity
            .clone();
        let mut display = TaskDisplay {
            identity,
            capture_key,
            reply_produced: false,
            deferred: false,
            held_ms: None,
            attempted: false,
        };
        let mut running = task();
        running.status = BgTaskStatus::Running;
        let bodies = bash_bodies(&running, Some(0), None);
        bash_reply_in(&registry, &mut display, bodies, true);
        assert!(display.reply_produced && display.deferred);
        bash_reply_persisted_in(&registry, &display);
        reply_in(&registry, &ledger, true, false, Some("running"));
    }
    assert_eq!(
        TEST_SINK.with(|sink| sink
            .borrow()
            .as_ref()
            .unwrap()
            .iter()
            .filter(|entry| entry.kind == DisplayKind::Record)
            .count()),
        64
    );
    let mut call = subc_protocol::tool_call::ToolCallRequest::new("edit", json!({}));
    call.call_key = Some("foreground".into());
    call.schema_pin = crate::subc::tool_views::SHIPPED
        .keys()
        .find(|pin| pin.starts_with("tp1:edit:"))
        .cloned();
    let ledger = crate::subc::tool_provider::LedgerEdge::key(&route, "foreground");
    register_in(&registry, &ledger, &route, &call);
    TEST_SINK.with(|sink| sink.replace(None));
    assert!(registry.lock().unwrap().contains_key(&key(&ledger)));
}

struct Fixture {
    _dir: tempfile::TempDir,
    key: Key,
    capture: Arc<Mutex<Capture>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        CALLS.lock().unwrap().remove(&key(&self.key));
        TEST_SINK.with(|sink| {
            sink.replace(None);
        });
    }
}
fn fixture(tool: &str, name: &str) -> Fixture {
    fixture_with_pin(tool, name, None)
}

fn fixture_with_pin(tool: &str, name: &str, pin: Option<String>) -> Fixture {
    fixture_with_call(tool, name, pin, json!({}))
}

fn fixture_with_call(tool: &str, name: &str, pin: Option<String>, arguments: Value) -> Fixture {
    TEST_SINK.with(|sink| {
        sink.replace(Some(Vec::new()));
    });
    let (dir, root) = crate::subc::test_support::test_root(name);
    let mut route = crate::subc::test_support::route_identity(&root, name);
    let data = Arc::get_mut(&mut route.0).unwrap();
    data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
    if let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
        &mut data.spawn_principal
    {
        *principal_id = Some("reserved:broca".into());
    }
    let mut call = subc_protocol::tool_call::ToolCallRequest::new(tool, arguments);
    call.call_key = Some(name.into());
    call.schema_pin = Some(pin.unwrap_or_else(|| {
        crate::subc::tool_views::SHIPPED
            .keys()
            .find(|pin| {
                if tool == "bash" {
                    crate::subc::tool_views::has_bash_tail(pin)
                } else {
                    pin.starts_with(&format!("tp1:{tool}:"))
                }
            })
            .unwrap()
            .clone()
    }));
    let key_value = crate::subc::tool_provider::LedgerEdge::key(&route, name);
    register(&key_value, &route, &call);
    let capture = CALLS.lock().unwrap()[&key(&key_value)].clone();
    Fixture {
        _dir: dir,
        key: key_value,
        capture,
    }
}
fn publications() -> Vec<Publication> {
    TEST_SINK.with(|sink| sink.borrow().clone().unwrap())
}
fn held(f: &Fixture) {
    reply(&f.key, true, false, None);
    f.capture.lock().unwrap().held_at = Some(Instant::now() - Duration::from_secs(2));
}
fn task() -> PersistedTask {
    PersistedTask::starting(
        "bash-demo1".into(),
        "s".into(),
        "printf ok".into(),
        PathBuf::from("."),
        None,
        None,
        true,
        false,
    )
}
fn terminal_bodies(metadata: &PersistedTask, stdout: &str, stderr: &str) -> BashBodies {
    let mut bodies = bash_bodies(
        metadata,
        Some((stdout.len() + stderr.len()) as u64),
        Some((stdout.into(), stderr.into())),
    );
    bodies.tail = bash_tail::from_streams(metadata, stdout, stderr, |text| Some(text.into()));
    bodies
}

fn terminal(f: &Fixture, display: &mut TaskDisplay, status: BgTaskStatus, exit: Option<i64>) {
    let mut metadata = task();
    metadata.status = status;
    metadata.exit_code = exit;
    metadata.group_kill_sent = metadata.status == BgTaskStatus::Killed;
    let bodies = terminal_bodies(&metadata, "ok\n", "");
    let snapshot = display.clone();
    if display.reply_produced && display.deferred {
        display.attempted = true;
    }
    bash_terminal(&snapshot, bodies, "bash-demo1", Some(2400));
    let capture = f.capture.lock().unwrap();
    assert!(capture.terminal || capture.finished);
}

fn prepare_durable_bash_reply(
    f: &Fixture,
) -> (
    PersistedTask,
    crate::bash_background::persistence::ResolvedTask,
) {
    let _capture = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    let mut running = task();
    running.task_id = "bash-0123456789abcdef".into();
    running.status = BgTaskStatus::Running;
    bash_reply(&mut display, bash_bodies(&running, Some(0), None), true);
    running.display = Some(display);
    let layout = crate::bash_background::persistence::create_task_layout(
        f._dir.path(),
        &running.session_id,
        &running.task_id,
    )
    .unwrap();
    crate::bash_background::persistence::write_task_at(&layout, &running).unwrap();
    let persisted = crate::bash_background::persistence::read_task(&layout.paths.json).unwrap();
    (persisted, layout)
}

fn complete_durable_bash_reply(
    mut metadata: PersistedTask,
    layout: &crate::bash_background::persistence::ResolvedTask,
) {
    metadata.status = BgTaskStatus::Completed;
    metadata.exit_code = Some(0);
    let snapshot = metadata.display.clone().unwrap();
    assert!(snapshot.reply_produced && snapshot.deferred && !snapshot.attempted);
    metadata.display.as_mut().unwrap().attempted = true;
    crate::bash_background::persistence::write_task_at(layout, &metadata).unwrap();
    let bodies = terminal_bodies(&metadata, "ok\n", "");
    bash_terminal(&snapshot, bodies, &metadata.task_id, Some(2400));
}

#[test]
fn pipeline_review_bash_handoff_preserves_completion_record_and_detail() {
    let publish = |name, detach| {
        let f = fixture("bash", name);
        let (persisted, layout) = prepare_durable_bash_reply(&f);
        if detach {
            bash_reply_persisted(persisted.display.as_ref().unwrap());
            assert!(
                CALLS.lock().unwrap().contains_key(&key(&f.key)),
                "launch not yet queued"
            );
        }
        reply(&f.key, false, false, None);
        assert_eq!(CALLS.lock().unwrap().contains_key(&key(&f.key)), !detach);
        assert_eq!(publications().len(), 1);
        complete_durable_bash_reply(persisted, &layout);
        let records = publications();
        assert_eq!(records.len(), 3);
        assert_eq!(records[1].kind, DisplayKind::Detail);
        assert_eq!(records[2].kind, DisplayKind::Completion);
        [records[1].body.clone(), records[2].body.clone()]
    };
    assert_eq!(
        publish("bash-durable-handoff", true),
        publish("bash-retained-capture", false)
    );
}

#[test]
fn pipeline_review_bash_terminal_between_launch_and_handoff_completes_once() {
    let f = fixture("bash", "bash-terminal-during-handoff");
    let (persisted, layout) = prepare_durable_bash_reply(&f);
    let display = persisted.display.clone().unwrap();
    reply(&f.key, false, false, None);
    assert!(CALLS.lock().unwrap().contains_key(&key(&f.key)));
    complete_durable_bash_reply(persisted, &layout);
    bash_reply_persisted(&display);
    reply(&f.key, false, false, None);
    let kinds: Vec<_> = publications()
        .into_iter()
        .map(|record| record.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            DisplayKind::Record,
            DisplayKind::Detail,
            DisplayKind::Completion
        ]
    );
}

#[test]
fn bash_tail_foreground_publishes_after_record_and_detail_only_when_nonempty() {
    for (name, stdout, expected_tail) in [
        ("bash-tail-finished", "ok\n", Some(json!([{"text":"ok"}]))),
        ("bash-tail-empty", "\n\x1b[0m\t\n", None),
    ] {
        let f = fixture("bash", name);
        let _active = enter(Some(&f.key));
        let mut display = current_task().unwrap();
        let mut metadata = task();
        metadata.status = BgTaskStatus::Completed;
        metadata.exit_code = Some(0);
        bash_reply(&mut display, terminal_bodies(&metadata, stdout, ""), false);
        reply(&f.key, false, false, None);
        reply(&f.key, false, false, None);

        let writes = publications();
        assert_eq!(writes[0].kind, DisplayKind::Record);
        assert!(writes[0].body.get("tail").is_none());
        assert_eq!(writes[1].kind, DisplayKind::Detail);
        assert_eq!(writes[1].body["stdout"], stdout);
        if let Some(tail) = expected_tail {
            assert_eq!(writes.len(), 3);
            assert_eq!(writes[2].kind, DisplayKind::Completion);
            assert_eq!(writes[2].body["phase"], "foreground_finished");
            assert_eq!(writes[2].body["tail"], tail);
        } else {
            assert_eq!(writes.len(), 2);
        }
    }
}

#[test]
fn display_versioned_bash_pin_publishes_the_legacy_rich_record_and_tail() {
    use cortexkit_role_tool_provider::call::SchemaPin;

    let bash = crate::subc::tool_provider::versions::current_pin_tools()
        .find(|tool| tool.name == "bash")
        .unwrap();
    let legacy = SchemaPin::new(&bash.name, &bash.schema_digest, bash.semantics)
        .encode()
        .unwrap();
    let versioned = bash.schema_pin().encode().unwrap();
    let run = |name, pin: String| {
        let f = fixture_with_pin("bash", name, Some(pin.clone()));
        let _active = enter(Some(&f.key));
        let mut display = current_task().unwrap();
        let mut metadata = task();
        metadata.status = BgTaskStatus::Completed;
        metadata.exit_code = Some(0);
        metadata.display = Some(display.clone());
        let mut bodies = bash_bodies(&metadata, Some(3), Some(("ok\n".into(), "".into())));
        bodies.tail = bash_tail(&metadata, "ok\n", "", &|text| Some(text.into()));
        bash_reply(&mut display, bodies, false);
        f.capture.lock().unwrap().processing_ms = 12;
        reply(&f.key, false, false, None);
        publications()
            .into_iter()
            .map(|publication| {
                assert_eq!(publication.identity.schema_pin, pin);
                (publication.kind, publication.body)
            })
            .collect::<Vec<_>>()
    };
    let legacy = run("display-legacy-bash", legacy);
    let versioned = run("display-versioned-bash", versioned);
    assert_eq!(versioned, legacy);
    assert_eq!(versioned[0].0, DisplayKind::Record);
    assert_eq!(versioned[1].0, DisplayKind::Detail);
    assert_eq!(versioned[2].0, DisplayKind::Completion);
    assert_eq!(versioned[2].1["tail"], json!([{"text":"ok"}]));
}

#[test]
fn bash_tail_matches_occipital_line_bytes_without_inferring_tone_from_text() {
    let fixture = include_bytes!(
        "../../../../../aft/tests/fixtures/tool_views/phone-reader-tool-tail-v3/03-records.json"
    );
    let mut expected: Value = serde_json::from_slice(fixture).unwrap();
    let mut metadata = task();
    metadata.status = BgTaskStatus::Completed;
    let stdout = "discarded\nrunning 12 tests\n";
    let stderr = "test result: ok. 12 passed; 0 failed\nwarning: 1 test took over 60 s\n";
    metadata.exit_code = Some(0);
    let success = terminal_bodies(&metadata, stdout, stderr).tail.unwrap();
    assert_eq!(success[2]["tone"], "muted");
    // The reference supplies a danger tone on an invented successful run.
    // AFT produces that same line representation only on a failed run.
    metadata.exit_code = Some(1);
    expected["result"]["calls"]["ck_test"]["completion"]["tail"] =
        terminal_bodies(&metadata, stdout, stderr).tail.unwrap();
    assert_eq!(
        cortexkit_role_tool_display::canonical_body(expected.as_object().unwrap()).unwrap(),
        fixture.as_slice(),
    );
}

#[test]
fn bash_tail_strips_ansi_and_controls_before_counting_unicode_scalars() {
    let mut metadata = task();
    metadata.status = BgTaskStatus::Completed;
    metadata.exit_code = Some(0);
    metadata.mode = crate::bash_background::persistence::BgMode::Pty;
    let capped = "é🦀".repeat(100);
    let stdout =
        format!("first\r\n\x1b]0;discard this title\x07\t\r\n\x1b[31m{capped}Z\x1b[0m\n\x00\n");
    assert_eq!(
        terminal_bodies(&metadata, &stdout, "duplicate PTY capture").tail,
        Some(json!([{"text":"first"}, {"text":capped}])),
    );
}

#[test]
fn held_file_completion_excludes_held_time_and_aggregates_actual_changes() {
    let f = fixture("edit", "display-held-file");
    held(&f);
    let _active = enter(Some(&f.key));
    let path = f._dir.path().join("a.rs");
    std::fs::write(&path, "new\n").unwrap();
    file(
        path.to_str().unwrap(),
        None,
        Some("old\n"),
        Some("new\n"),
        "modified",
    );
    f.capture.lock().unwrap().began = Some(Instant::now() - Duration::from_millis(12));
    handler_ready(
        Some(&f.key),
        &crate::protocol::Response::success("test", json!({})),
    );
    reply(&f.key, false, false, None);
    let writes = publications();
    assert_eq!(
        writes
            .iter()
            .filter(|entry| entry.kind == DisplayKind::Record)
            .count(),
        1
    );
    let completion = writes
        .iter()
        .find(|entry| entry.kind == DisplayKind::Completion)
        .unwrap();
    assert_eq!(completion.body["fileCount"], 1);
    assert_eq!(completion.body["addedLines"], 1);
    assert!(completion.body["heldMs"].as_u64().unwrap() >= 2000);
    assert!(completion.body["durationMs"].as_u64().unwrap() < 1000);
    assert_eq!(
        writes
            .iter()
            .filter(|entry| entry.kind == DisplayKind::Detail)
            .count(),
        1
    );
}

#[test]
fn held_bash_foreground_completes_once_after_the_reply_is_produced() {
    let f = fixture("bash", "display-held-foreground");
    held(&f);
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    terminal(&f, &mut display, BgTaskStatus::Completed, Some(0));
    assert_eq!(
        publications().len(),
        1,
        "terminal race must wait for the original reply"
    );
    let mut metadata = task();
    metadata.status = BgTaskStatus::Completed;
    metadata.exit_code = Some(0);
    bash_reply(
        &mut display,
        bash_bodies(&metadata, Some(3), Some(("ok\n".into(), "".into()))),
        false,
    );
    reply(&f.key, false, false, None);
    reply(&f.key, false, false, None);
    let writes = publications();
    let completed: Vec<_> = writes
        .iter()
        .filter(|entry| entry.kind == DisplayKind::Completion)
        .collect();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].body["phase"], "foreground_finished");
    assert_eq!(completed[0].body["tail"], json!([{"text":"ok"}]));
    assert!(completed[0].body.get("taskId").is_none());
    assert!(completed[0].body.get("heldMs").is_some());
}

fn held_background_case(name: &str, status: BgTaskStatus, exit: Option<i64>, reason: Option<&str>) {
    let f = fixture("bash", name);
    held(&f);
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    let mut running = task();
    running.status = BgTaskStatus::Running;
    bash_reply(&mut display, bash_bodies(&running, Some(0), None), true);
    reply(&f.key, false, false, None);
    assert_eq!(
        publications().len(),
        1,
        "releasing a hold into background work is not a completion"
    );
    terminal(&f, &mut display, status.clone(), exit);
    terminal(&f, &mut display, status.clone(), exit);
    let writes = publications();
    let completed: Vec<_> = writes
        .iter()
        .filter(|entry| entry.kind == DisplayKind::Completion)
        .collect();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].body["phase"], "background_finished");
    let tail = if status == BgTaskStatus::Completed && exit == Some(0) {
        json!([{"text":"ok"}])
    } else {
        json!([{"text":"ok","tone":"danger"}])
    };
    assert_eq!(completed[0].body["tail"], tail);
    assert!(completed[0].body["heldMs"].as_u64().unwrap() >= 2000);
    assert_eq!(
        completed[0].body.get("reason").and_then(Value::as_str),
        reason
    );
    assert_eq!(
        completed[0].body.get("exitCode").and_then(Value::as_i64),
        exit
    );
    assert_eq!(
        writes
            .iter()
            .filter(|entry| entry.kind == DisplayKind::Detail)
            .count(),
        1
    );
    if reason == Some("fate_unknown") {
        assert!(completed[0].body.get("endReason").is_none());
    }
}
#[test]
fn held_background_records_exit_not_hold_release() {
    held_background_case("display-held-exit", BgTaskStatus::Completed, Some(0), None);
}
#[test]
fn held_background_reaped_process_records_killed() {
    held_background_case(
        "display-held-killed",
        BgTaskStatus::Killed,
        None,
        Some("killed"),
    );
}
#[test]
fn held_background_timeout_records_observed_code() {
    held_background_case(
        "display-held-timeout",
        BgTaskStatus::TimedOut,
        Some(124),
        Some("timed_out"),
    );
}
#[test]
fn held_background_unknown_fate_writes_no_completion_or_terminal_detail() {
    let f = fixture("bash", "display-held-unknown");
    held(&f);
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    let mut running = task();
    running.status = BgTaskStatus::Running;
    bash_reply(&mut display, bash_bodies(&running, Some(0), None), true);
    reply(&f.key, false, false, None);
    terminal(&f, &mut display, BgTaskStatus::FateUnknown, None);
    terminal(&f, &mut display, BgTaskStatus::FateUnknown, None);
    let writes = publications();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].kind, DisplayKind::Record);
}

#[test]
fn refused_hold_is_an_error_with_consent_or_permission_reason() {
    for (name, reason) in [
        ("display-refused-consent", "consent"),
        ("display-refused-permission", "permission_denied"),
    ] {
        let f = fixture("bash", name);
        held(&f);
        reply(&f.key, false, true, Some(reason));
        let writes = publications();
        let completion = writes
            .iter()
            .find(|entry| entry.kind == DisplayKind::Completion)
            .unwrap();
        assert_eq!(completion.body["outcome"], "error");
        assert_eq!(completion.body["reason"], reason);
        assert!(writes.iter().all(|entry| entry.kind != DisplayKind::Detail));
    }
}

#[test]
fn display_identity_uses_attested_principal_and_never_plugin_arguments() {
    let f = fixture("edit", "display-plugin-rejection");
    let (_, root) = crate::subc::test_support::test_root("display-plugin-route");
    for harness in ["opencode", "pi"] {
        let route = crate::subc::test_support::route_identity_with_harness(
            &root,
            "plugin",
            crate::subc::BindTrust::FirstParty,
            harness,
        );
        let mut call = subc_protocol::tool_call::ToolCallRequest::new(
            "edit",
            json!({"runner":{"kind":"reserved","module_id":"broca"},"call_key":"spoofed","schema_pin":f.capture.lock().unwrap().identity.schema_pin}),
        );
        call.call_key = Some("plugin-key".into());
        call.schema_pin = Some(f.capture.lock().unwrap().identity.schema_pin.clone());
        let key_value = crate::subc::tool_provider::LedgerEdge::key(&route, "plugin-key");
        register(&key_value, &route, &call);
        assert!(!CALLS.lock().unwrap().contains_key(&key(&key_value)));
    }
    reply(&f.key, false, false, None);
    assert!(publications().iter().all(|entry| entry.identity.runner
        == Principal::Reserved {
            module_id: "broca".into()
        }));
}

#[test]
fn exactly_one_capability_declaration_including_warming_is_required() {
    let entry = |id: &str, capability: &str, ready: bool| -> subc_client_rs::CatalogEntry {
        serde_json::from_value(json!({"module_id":id,"ready":ready,"roles":[],"control_ops":[],"capabilities":{"provides":[capability],"requires":[],"must_never_reach":[]}})).unwrap()
    };
    assert!(declared_display(&[]).is_none());
    assert!(declared_display(&[entry("occipital", "app-server/v1", true)]).is_none());
    assert_eq!(
        declared_display(&[entry("arbitrary-name", "tool-display/v1", false)]).as_deref(),
        Some("arbitrary-name")
    );
    assert!(declared_display(&[
        entry("a", "tool-display/v1", true),
        entry("b", "tool-display/v1", false)
    ])
    .is_none());
}

#[test]
fn catalog_state_gates_display_writer_claimants() {
    let mut entries: Vec<subc_client_rs::CatalogEntry> = serde_json::from_value(json!([
        {"module_id":"stopped-display","state":"stopped","roles":[],"control_ops":[],
         "capabilities":{"provides":["tool-display/v1"],"requires":[]}},
        {"module_id":"running-display","state":"running","ready":false,"roles":[],"control_ops":[],
         "capabilities":{"provides":["tool-display/v1"],"requires":[]}}
    ]))
    .unwrap();
    assert!(declared_display(&entries[..1]).is_none());
    assert!(
        crate::late_result_bus::display::display_claimants(&entries[..1])
            .next()
            .is_none()
    );
    assert_eq!(
        declared_display(&entries).as_deref(),
        Some("running-display")
    );
    for state in [
        subc_client_rs::CatalogState::Restarting,
        subc_client_rs::CatalogState::Starting,
    ] {
        entries[1].state = Some(state);
        assert_eq!(
            declared_display(&entries).as_deref(),
            Some("running-display")
        );
    }
}

#[cfg(unix)]
#[test]
fn symlink_targets_outside_the_project_are_not_project_relative() {
    let f = fixture("write", "display-outside");
    let external = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(external.path(), f._dir.path().join("escape")).unwrap();
    assert!(relative(f._dir.path(), &f._dir.path().join("escape/a.txt")).is_none());
}

#[test]
fn a_file_change_without_a_text_baseline_has_no_diff_or_line_counts() {
    let f = fixture("write", "display-non-text");
    let _active = enter(Some(&f.key));
    file("a.txt", None, None, Some("new\n"), "modified");
    let (record, detail) = file_bodies(&f.capture.lock().unwrap(), true);
    let detail = detail.unwrap();
    assert_eq!(record["modifiedCount"], 1);
    assert!(record.get("addedLines").is_none());
    assert!(record.get("removedLines").is_none());
    assert_eq!(
        detail["files"],
        json!([{"change":"modified","path":"a.txt"}])
    );
}

#[test]
fn created_deleted_moved_and_repeated_hunks_count_actual_final_states() {
    let f = fixture("apply_patch", "display-file-categories");
    let _active = enter(Some(&f.key));
    let path = f._dir.path().join("a.rs");
    std::fs::write(&path, "final\n").unwrap();
    file(
        path.to_str().unwrap(),
        None,
        Some(""),
        Some("intermediate\n"),
        "created",
    );
    file(
        path.to_str().unwrap(),
        None,
        Some("intermediate\n"),
        Some("final\n"),
        "modified",
    );
    let cancelled = f._dir.path().join("cancelled.rs");
    file(
        cancelled.to_str().unwrap(),
        None,
        Some(""),
        Some("temporary\n"),
        "created",
    );
    file(
        cancelled.to_str().unwrap(),
        None,
        Some("temporary\n"),
        Some(""),
        "deleted",
    );
    let moved = f._dir.path().join("b.rs");
    std::fs::write(&moved, "same\n").unwrap();
    file(
        moved.to_str().unwrap(),
        Some(f._dir.path().join("old.rs").to_str().unwrap()),
        Some("same\n"),
        Some("same\n"),
        "moved",
    );
    let (record, detail) = file_bodies(&f.capture.lock().unwrap(), true);
    assert_eq!(record["fileCount"], 2);
    assert_eq!(record["createdCount"], 1);
    assert_eq!(record["movedCount"], 1);
    assert_eq!(record["deletedCount"], 0);
    assert_eq!(record["addedLines"], 1);
    assert!(record.get("path").is_none());
    assert_eq!(detail.unwrap()["files"].as_array().unwrap().len(), 2);
}

#[test]
fn multi_file_edit_details_name_each_files_run_of_hunks() {
    let f = fixture("edit", "display-edit-file-hunks");
    let _active = enter(Some(&f.key));
    // Changes on lines 2 and 18 sit too far apart to share a hunk.
    let far_apart = |changed: &str| {
        let mut lines: Vec<String> = (1..=20).map(|n| n.to_string()).collect();
        lines[1] = changed.to_owned();
        lines[17] = changed.to_owned();
        lines.join("\n") + "\n"
    };
    for (name, before, after) in [
        ("a.rs", "old\n".to_owned(), "new\n".to_owned()),
        ("b.rs", far_apart("old"), far_apart("new")),
    ] {
        let path = f._dir.path().join(name);
        std::fs::write(&path, &after).unwrap();
        file(
            path.to_str().unwrap(),
            None,
            Some(&before),
            Some(&after),
            "modified",
        );
    }
    let (record, detail) = file_bodies(&f.capture.lock().unwrap(), true);
    let detail = detail.unwrap();
    assert_eq!(record["fileCount"], 2);
    assert_eq!(detail["hunks"].as_array().unwrap().len(), 3);
    assert_eq!(
        detail["files"],
        json!([
            {"change":"modified","path":"a.rs","firstHunk":0,"hunkCount":1},
            {"change":"modified","path":"b.rs","firstHunk":1,"hunkCount":2}
        ])
    );
}

#[test]
fn exact_file_producer_matches_frozen_example_before_the_canonical_limit() {
    for tool in ["write", "patch", "apply_patch", "edit"] {
        let f = fixture(tool, &format!("display-file-exact-{tool}"));
        let _active = enter(Some(&f.key));
        let path = f._dir.path().join("src/a.rs");
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "new\n").unwrap();
        file(
            path.to_str().unwrap(),
            None,
            Some("old\n"),
            Some("new\n"),
            "modified",
        );
        let (mut record, detail) = file_bodies(&f.capture.lock().unwrap(), true);
        record["durationMs"] = json!(12);
        assert_eq!(
            record,
            json!({"durationMs":12,"outcome":"success","fileCount":1,"modifiedCount":1,"createdCount":0,"deletedCount":0,"movedCount":0,"addedLines":1,"removedLines":1,"path":"src/a.rs"})
        );
        let expected = if tool == "edit" {
            json!({"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":"src/a.rs"}],
            "hunks":[{"title":"Change 1 · line 1","oldStart":1,"newStart":1,"lines":[{"kind":"delete","text":"old"},{"kind":"add","text":"new"}]}]})
        } else {
            json!({"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":"src/a.rs","diff":"--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-old\n+new\n"}]})
        };
        assert_eq!(detail.unwrap(), expected, "{tool}");
    }
}

#[test]
fn retries_stop_on_real_divergence_and_success_but_not_ack_loss() {
    assert_eq!(write_reply(br#"{"result":"stored"}"#), WriteReply::Stored);
    assert_eq!(
        write_reply(br#"{"result":"already_stored"}"#),
        WriteReply::Stored
    );
    for code in [
        "display_write_conflict",
        "display_too_large",
        "display_writer_unverified",
        "invalid_params",
    ] {
        assert_eq!(
            write_reply(&serde_json::to_vec(&json!({"code":code})).unwrap()),
            WriteReply::Refused
        );
    }
    assert_eq!(
        write_reply(br#"{"code":"module_warming"}"#),
        WriteReply::Retry
    );
    assert_eq!(write_reply(b"lost ack"), WriteReply::Retry);
}

#[test]
fn full_display_wake_queue_coalesces_without_blocking_admission() {
    let (wake, mut receiver) = tokio::sync::mpsc::channel(1);
    let writer = Writer {
        wake,
        ..test_writer(PathBuf::new())
    };
    let identity = Identity {
        runner: Principal::Reserved {
            module_id: "broca".into(),
        },
        call_key: "nonblocking".into(),
        schema_pin: crate::subc::tool_views::SHIPPED
            .keys()
            .next()
            .unwrap()
            .clone(),
    };
    assert_eq!(
        enqueue_batch(
            &writer,
            identity.clone(),
            vec![(
                DisplayKind::Record,
                json!({"durationMs":1,"outcome":"success"})
            )],
        ),
        1
    );
    assert_eq!(
        enqueue_batch(
            &writer,
            identity,
            vec![(DisplayKind::Detail, json!({"schema":"test/detail/1"}))],
        ),
        1
    );
    assert!(receiver.try_recv().is_ok());
    assert!(receiver.try_recv().is_err());
    assert!(writer.outbox.lock().pop_due(Instant::now()).is_some());
}

#[test]
fn native_edit_write_and_patch_publish_unmasked_diffs_inside_and_outside_the_project() {
    use crate::protocol::RawRequest;
    let external = tempfile::tempdir().unwrap();
    let new_line = "password=synthetic-test-value";
    for (tool, outside) in ["write", "edit", "apply_patch"]
        .into_iter()
        .flat_map(|tool| [(tool, false), (tool, true)])
    {
        let input = if outside {
            // The native write target and the patch result path have been
            // normalized; the diff must keep the input's absolute spelling.
            external.path().join("./a.txt").to_str().unwrap().to_owned()
        } else {
            "a.txt".to_owned()
        };
        let patch = format!(
            "*** Begin Patch\n*** Update File: {input}\n@@\n-old\n+{new_line}\n*** End Patch"
        );
        let f = fixture_with_call(
            tool,
            &format!("display-native-{tool}-{outside}"),
            None,
            match tool {
                "write" => json!({"path":input,"content":format!("{new_line}\n")}),
                "edit" => json!({"path":input,"edits":[{"oldString":"old","newString":new_line}]}),
                _ => json!({"patchText":patch}),
            },
        );
        let ctx = crate::subc::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(f._dir.path().into());
            config.storage_dir = Some(f._dir.path().join("storage"));
            config.format_on_edit = false;
            config.file_access.outside_project = aft_base::config::OutsideProject::Ask;
        });
        let dir = if outside {
            external.path()
        } else {
            f._dir.path()
        };
        let path = dir.join("a.txt");
        std::fs::write(&path, "old\n").unwrap();
        let mut request = match tool {
            "write" => json!({"file":path,"content":format!("{new_line}\n")}),
            "edit" => json!({"file":path,"match":"old","replacement":new_line}),
            _ => json!({"patch_text":patch}),
        };
        request["id"] = json!("native");
        request["command"] = json!(tool);
        let request: RawRequest = serde_json::from_value(request).unwrap();
        let _active = enter(Some(&f.key));
        let response = match tool {
            "write" => crate::commands::write::handle_write(&request, &ctx),
            "edit" => crate::commands::edit_match::handle_edit_match(&request, &ctx),
            _ => crate::commands::apply_patch::handle_apply_patch(&request, &ctx),
        };
        assert!(response.success, "{tool}: {response:?}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{new_line}\n")
        );
        assert!(response.data.get("view").is_none());
        assert!(response.data.get("record").is_none());
        handler_ready(Some(&f.key), &response);
        reply(&f.key, false, false, None);
        let writes = publications();
        let record = &writes[0].body;
        assert_eq!(record["outcome"], "success", "{tool}: {record}");
        assert_eq!(record["fileCount"], 1, "{tool}: {record}");
        assert_eq!(record["modifiedCount"], 1);
        let detail = &writes[1].body;
        let mut file = if outside {
            assert_eq!(record["location"], "outside_project");
            assert_eq!(detail["location"], "outside_project");
            assert!(record.get("path").is_none());
            json!({"change":"modified","location":"outside_project"})
        } else {
            assert_eq!(record["path"], "a.txt");
            json!({"change":"modified","path":"a.txt"})
        };
        if tool == "edit" {
            assert_eq!(
                detail["hunks"][0]["lines"],
                json!([
                    {"kind":"delete","text":"old"}, {"kind":"add","text":new_line}
                ])
            );
        } else {
            let (old, new) = if outside {
                (input.as_str(), input.as_str())
            } else {
                ("a/a.txt", "b/a.txt")
            };
            file["diff"] = json!(format!(
                "--- {old}\n+++ {new}\n@@ -1 +1 @@\n-old\n+{new_line}\n"
            ));
        }
        assert_eq!(detail["files"], json!([file]), "{tool}, outside={outside}");
    }
}

fn small_outside_edit(case: &str) -> (Identity, Vec<(DisplayKind, Value)>) {
    let f = fixture("edit", &format!("display-missing-detail-{case}"));
    let external = tempfile::tempdir().unwrap();
    let path = external.path().join("file.txt");
    std::fs::write(&path, "new\n").unwrap();
    let _active = enter(Some(&f.key));
    file(
        path.to_str().unwrap(),
        None,
        Some("old\nsecond\n"),
        Some("new\n"),
        "modified",
    );
    handler_ready(
        Some(&f.key),
        &crate::protocol::Response::success("test", json!({})),
    );
    reply(&f.key, false, false, None);
    let [record, detail]: [_; 2] = publications().try_into().ok().unwrap();
    assert_eq!(record.kind, DisplayKind::Record);
    assert_eq!(record.body["outcome"], "success");
    assert_eq!(record.body["addedLines"], 1);
    assert_eq!(record.body["removedLines"], 2);
    assert_eq!(record.body["location"], "outside_project");
    assert!(record.body.get("path").is_none());
    assert_eq!(detail.kind, DisplayKind::Detail);
    assert_eq!(record.batch_start, detail.batch_start);
    assert_eq!(
        detail.body["hunks"][0]["lines"].as_array().unwrap().len(),
        3
    );
    (
        record.identity,
        vec![(record.kind, record.body), (detail.kind, detail.body)],
    )
}

fn check_edit_detail_admission_while_writer_busy<T>(
    writer: &Writer,
    contended_lock: &parking_lot::Mutex<T>,
    mut receiver: tokio::sync::mpsc::Receiver<()>,
    case: &str,
) {
    let (identity, snapshots) = small_outside_edit(case);
    let run = |release_early: bool| {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let identity = identity.clone();
        let snapshots = snapshots.clone();
        std::thread::scope(|scope| {
            let held = contended_lock.lock();
            scope.spawn(move || {
                if release_early {
                    // The lock is released after a short probe. A long wait keeps the
                    // check from depending on this thread being rescheduled within
                    // the 50 ms production window on a loaded runner.
                    ADMISSION_WAIT_FOR_TEST.with(|wait| wait.set(Some(Duration::from_secs(30))));
                }
                let began = Instant::now();
                started_tx.send(()).unwrap();
                let admitted = enqueue_batch(writer, identity, snapshots);
                done_tx.send((admitted, began.elapsed())).unwrap();
            });
            let started = started_rx.recv_timeout(Duration::from_secs(30));
            let probe = if release_early {
                Duration::from_millis(5)
            } else {
                Duration::from_secs(30)
            };
            let first = done_rx.recv_timeout(probe);
            drop(held);
            started.expect("admission thread started");
            if release_early {
                assert_eq!(first, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
                done_rx
                    .recv_timeout(Duration::from_secs(30))
                    .expect("admission after release")
            } else {
                first.expect("admission returned while the lock was still held")
            }
        })
    };

    let before = counters::snapshot()["enqueue_detail_wait_expired"]
        .as_u64()
        .unwrap_or(0);
    let (admitted, elapsed) = run(false);
    assert_eq!(admitted, 0);
    assert!(
        elapsed >= ADMISSION_WAIT,
        "dropped detail after only {elapsed:?}"
    );
    assert!(
        counters::snapshot()["enqueue_detail_wait_expired"]
            .as_u64()
            .unwrap()
            > before
    );
    assert!(writer.outbox.lock().pop_due(Instant::now()).is_none());
    assert!(receiver.try_recv().is_err());

    assert_eq!(
        run(true).0,
        2,
        "short contention should not lose either snapshot"
    );
    assert!(receiver.try_recv().is_ok());
    assert!(receiver.try_recv().is_err(), "one wake for both snapshots");
    let now = Instant::now();
    let mut outbox = writer.outbox.lock();
    for kind in [DisplayKind::Record, DisplayKind::Detail] {
        let entry = outbox.pop_due(now).expect("both snapshots were queued");
        assert_eq!(entry.kind, kind);
        assert!(outbox.reads.read(&entry.record_id, now).is_some());
    }
    assert!(outbox.pop_due(now).is_none());
}

#[test]
fn edit_display_missing_detail_when_outbox_lock_is_busy() {
    let (wake, receiver) = tokio::sync::mpsc::channel(1);
    let writer = Writer {
        wake,
        ..test_writer(PathBuf::new())
    };
    check_edit_detail_admission_while_writer_busy(&writer, &writer.outbox, receiver, "outbox");
}

#[test]
fn edit_display_missing_detail_when_limits_lock_is_busy() {
    let (wake, receiver) = tokio::sync::mpsc::channel(1);
    let writer = Writer {
        wake,
        ..test_writer(PathBuf::new())
    };
    check_edit_detail_admission_while_writer_busy(&writer, &writer.limits, receiver, "limits");
}

fn writer_with_tiny_detail_limit() -> Writer {
    let writer = test_writer(PathBuf::new());
    // The role accepts a byte limit too small even for a detail with no files or hunks.
    let limits = display_limits(
        &serde_json::to_vec(&json!({"tool_display":
            cortexkit_role_tool_display::DisplayLimits::new(16_384, 32, 16_384, 0)
        }))
        .unwrap(),
    )
    .unwrap();
    *writer.limits.lock() = limits;
    writer
}

#[test]
#[ignore = "accepted best effort: a detail does not queue when the store budget is below its minimum size"]
fn edit_display_missing_detail_when_cached_store_limit_is_too_small() {
    let (identity, snapshots) = small_outside_edit("small-limit");
    assert_eq!(
        enqueue_batch(&writer_with_tiny_detail_limit(), identity, snapshots),
        2,
        "the cached limit omitted detail that could not be cut to fit"
    );
}

#[test]
fn edit_display_admission_keeps_record_when_detail_cannot_be_cut() {
    let (identity, snapshots) = small_outside_edit("pair-too-large");
    let writer = writer_with_tiny_detail_limit();
    let before = counters::value_for_test(EnqueueDetailTooLarge);
    assert_eq!(enqueue_batch(&writer, identity, snapshots), 1);
    let now = Instant::now();
    let mut outbox = writer.outbox.lock();
    assert_eq!(outbox.pop_due(now).unwrap().kind, DisplayKind::Record);
    assert!(outbox.pop_due(now).is_none());
    assert!(counters::value_for_test(EnqueueDetailTooLarge) > before);
}

#[test]
fn edit_display_emits_record_even_when_detail_is_invalid() {
    let f = fixture("edit", "invalid-display-detail");
    let before = counters::value_for_test(EmitInvalidDetail);
    assert!(emit_batch(
        &f.capture.lock().unwrap(),
        vec![
            (
                DisplayKind::Record,
                json!({"outcome":"success","durationMs":8})
            ),
            (
                DisplayKind::Detail,
                json!({"schema":"aft/files-detail/1","truncated":"yes"})
            ),
        ]
    ));
    let [record]: [_; 1] = publications().try_into().ok().unwrap();
    assert_eq!(record.kind, DisplayKind::Record);
    assert_eq!(record.body["outcome"], "success");
    assert!(counters::value_for_test(EmitInvalidDetail) > before);
}

#[tokio::test]
#[ignore = "accepted best effort: unannounced pending push snapshots do not survive restart"]
async fn edit_display_missing_detail_on_restart_after_only_the_record_is_sent() {
    let (identity, snapshots) = small_outside_edit("restart");
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("aft.db");
    let writer = test_writer(db.clone());
    assert_eq!(enqueue_batch(&writer, identity, snapshots), 2);
    let now = Instant::now();
    let detail_id = {
        let mut outbox = writer.outbox.lock();
        let record = outbox.pop_due(now).expect("the record reaches the sender");
        assert_eq!(record.kind, DisplayKind::Record);
        // The sender received success for the record; neither delivery path
        // has fetched or announced the pending detail yet.
        outbox.reads.push_finished(&record.record_id, now);
        let next = outbox.pop_due(now).expect("detail is still pending");
        assert_eq!(next.kind, DisplayKind::Detail);
        let id = next.record_id.clone();
        assert!(outbox.reads.read(&id, now).is_some());
        outbox.retry(next, now);
        id
    };
    drop(writer);

    let restarted = test_writer(db);
    let reader = Principal::Reserved {
        module_id: "reader".into(),
    };
    let restored = read_for_reader(
        &restarted,
        Some(&reader),
        Some("reader"),
        json!({"record_id":detail_id}),
        now,
        crate::db::display_records::now_ms(),
    )
    .await;
    assert!(
        restored.is_ok(),
        "restart lost the unannounced edit detail: {restored:?}"
    );
}

#[test]
fn native_partial_patch_keeps_raw_errors_and_publishes_only_project_mismatches() {
    let f = fixture("apply_patch", "display-partial-patch");
    let external = tempfile::tempdir().unwrap();
    let ctx = crate::subc::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(f._dir.path().into());
        config.storage_dir = Some(f._dir.path().join("storage"));
        config.format_on_edit = false;
        config.file_access.outside_project = aft_base::config::OutsideProject::Ask;
    });
    let first = f._dir.path().join("first.txt");
    let second = f._dir.path().join("second.txt");
    let third = f._dir.path().join("third.txt");
    let outside = external.path().join("outside.txt");
    for path in [&first, &second, &third, &outside] {
        std::fs::write(path, "old\n").unwrap();
    }
    let patch_text = format!(
        "*** Begin Patch\n\
         *** Update File: {}\n@@\n-old\n+new\n\
         *** Update File: {}\n@@\n-missing\n+new\n\
         *** Update File: {}\n@@\n-old\n+new\n\
         *** Update File: {}\n@@\n-also missing\n+new\n\
         *** End Patch",
        first.display(),
        second.display(),
        third.display(),
        outside.display()
    );
    let request = serde_json::from_value(json!({
        "id":"native","command":"apply_patch","patch_text":patch_text
    }))
    .unwrap();
    let _active = enter(Some(&f.key));
    let response = crate::commands::apply_patch::handle_apply_patch(&request, &ctx);
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["partial"], true);
    assert_eq!(std::fs::read_to_string(first).unwrap(), "new\n");
    assert_eq!(std::fs::read_to_string(second).unwrap(), "old\n");
    assert_eq!(std::fs::read_to_string(third).unwrap(), "new\n");
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "old\n");
    assert_eq!(response.data["failures"].as_array().unwrap().len(), 2);
    let project_error = response.data["failures"][0]["error"].as_str().unwrap();
    assert!(project_error.contains("Failed to find expected lines"));
    assert!(project_error.contains("Tried match tiers:"));

    handler_ready(Some(&f.key), &response);
    reply(&f.key, false, false, None);
    let writes = publications();
    let record = &writes[0].body;
    assert_eq!(record["outcome"], "partial");
    assert_eq!(record["fileCount"], 2);
    let detail = &writes[1].body;
    assert_eq!(detail["files"].as_array().unwrap().len(), 2);
    assert_eq!(detail["patchFailureCount"], 2);
    assert_eq!(detail["patchFileCount"], 4);
    assert_eq!(
        detail["patchFailures"],
        json!([{"path":"second.txt","kind":"expected_lines","hunkIndex":0,"hunks":[
            {"title":"Looked for","lines":[{"kind":"plain","text":"missing"}]}
        ]}])
    );
}

#[test]
fn edit_no_match_startup_then_daemon_registration_captures_once() {
    // Registration is process-wide; a new harness process also lets us exercise
    // the unregistered and standalone paths before daemon hooks can leak in.
    const CHILD: &str = "AFT_TEST_REPEAT_EDIT_REPORTER_REGISTRATION";
    if std::env::var_os(CHILD).is_none() {
        let name = concat!(
            module_path!(),
            "::edit_no_match_startup_then_daemon_registration_captures_once"
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name.split_once("::").unwrap().1, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let f = fixture("edit", "repeat-edit-reporter-registration");
    let root = f._dir.path();
    let path = root.join("a.txt");
    std::fs::write(&path, "the original text\n").unwrap();
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.into()),
            storage_dir: Some(root.join("storage")),
            ..Default::default()
        },
    ));
    let request = serde_json::from_value(json!({
        "id":"miss", "command":"edit_match", "file":path,
        "match":"absent", "replacement":"new"
    }))
    .unwrap();
    let run_edit = || {
        serde_json::to_value(crate::commands::edit_match::handle_edit_match(
            &request, &ctx,
        ))
        .unwrap()
    };
    let unregistered = run_edit();
    assert_eq!(unregistered["code"], "match_not_found");

    crate::subc::register_tool_callbacks();
    assert_eq!(run_edit(), unregistered);
    assert_eq!(edit_hunks::NO_MATCH_CAPTURES.with(std::cell::Cell::get), 0);
    assert!(!crate::db::call_ledger::held_result_projector_registered());

    // The actual attached entry runs both daemon registration sites before
    // attempting to open the connection file. No daemon is needed for this test.
    let missing = root.join("missing-connection.json");
    let result = crate::subc::run_subc_mode_with_registration(
        &missing,
        Arc::clone(&ctx),
        Arc::new(crate::context::Executor::new()),
        |_, _| panic!("the missing connection file cannot dispatch a tool"),
        None,
        None,
    );
    assert!(
        matches!(result, Err(crate::subc::SubcError::ConnectionFile { .. })),
        "{result:?}"
    );
    assert!(crate::db::call_ledger::held_result_projector_registered());

    // Activate the capture without `enter`, which also registers lower hooks.
    let _active = Guard(ACTIVE.with(|slot| slot.replace(Some(Arc::clone(&f.capture)))));
    assert_eq!(run_edit(), unregistered);
    assert_eq!(edit_hunks::NO_MATCH_CAPTURES.with(std::cell::Cell::get), 1);
    let capture = f.capture.lock().unwrap();
    let (record, detail) = capture.file_snapshot.as_ref().unwrap();
    assert_eq!(record["reason"], "no_match");
    assert_eq!(detail.as_ref().unwrap()["noMatchChange"], 1);
}

#[test]
fn batch_edit_no_match_publishes_plain_hunks_with_scalar_marks() {
    let f = fixture("edit", "display-batch-no-match");
    let ctx = crate::subc::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(f._dir.path().into());
        config.storage_dir = Some(f._dir.path().join("storage"));
    });
    let path = f._dir.path().join("a.txt");
    let looked = "héllo 🙂 a value at the end";
    let closest = "héllo 🙂 a value at the best end";
    std::fs::write(&path, format!("unrelated\n{closest}\n")).unwrap();
    let request = serde_json::from_value(json!({
        "id":"miss","command":"batch","file":path,
        "edits":[{"oldString":looked,"newString":"new"}]
    }))
    .unwrap();
    let _active = enter(Some(&f.key));
    let response = crate::commands::batch::handle_batch(&request, &ctx);
    assert!(!response.success);
    handler_ready(Some(&f.key), &response);
    reply(&f.key, false, true, Some("batch_edit_failed"));

    let writes = publications();
    assert_eq!(writes[0].body["reason"], "no_match");
    assert_eq!(writes[1].body["noMatchChange"], 1);
    assert_eq!(
        writes[1].body["hunks"],
        json!([
        {"title":"Looked for","lines":[{"kind":"plain","text":looked,"marks":[{"start":23,"end":23}]}]},
        {"title":"Closest text in the file · line 2","lines":[{"kind":"plain","text":closest,"marks":[{"start":23,"end":28}]}]}
        ])
    );
}

#[test]
fn publication_is_disabled_without_an_explicit_writer() {
    assert!(!enabled());
    assert!(current_task().is_none());
}

fn runner_route(f: &Fixture, module: &str) -> crate::subc::RouteIdentity {
    let root = crate::path_identity::ProjectRootId::from_path(f._dir.path()).unwrap();
    let mut route = crate::subc::test_support::route_identity(&root, "display-identity");
    let data = Arc::get_mut(&mut route.0).unwrap();
    data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
    if let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
        &mut data.spawn_principal
    {
        *principal_id = Some(format!("reserved:{module}"));
    }
    route
}

#[test]
fn direct_runner_calls_require_their_own_key_and_pin() {
    let f = fixture("edit", "display-direct-identity");
    let route = runner_route(&f, "broca");
    let pin = f.capture.lock().unwrap().identity.schema_pin.clone();
    for (name, call_key, schema_pin) in [
        ("missing-key", None, Some(pin.clone())),
        ("missing-pin", Some("missing-pin".to_owned()), None),
    ] {
        let mut call = subc_protocol::tool_call::ToolCallRequest::new("edit", json!({}));
        call.call_key = call_key;
        call.schema_pin = schema_pin;
        let ledger = crate::subc::tool_provider::LedgerEdge::key(&route, name);
        register(&ledger, &route, &call);
        assert!(!CALLS.lock().unwrap().contains_key(&key(&ledger)));
    }
    reply(&f.key, false, false, None);
    let writes = publications();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].identity.call_key, "display-direct-identity");
    assert_eq!(writes[0].identity.schema_pin, pin);
}

#[test]
fn relays_write_only_the_origin_identity_not_the_forwarders_key_or_pin() {
    let f = fixture("edit", "display-relay-base");
    let route = runner_route(&f, "basal");
    let pin = f.capture.lock().unwrap().identity.schema_pin.clone();
    let mut call = subc_protocol::tool_call::ToolCallRequest::new("edit", json!({}));
    call.call_key = Some("forwarder-key".into());
    call.schema_pin = Some(
        crate::subc::tool_views::SHIPPED
            .keys()
            .find(|pin| pin.starts_with("tp1:bash:"))
            .unwrap()
            .clone(),
    );
    call.origin = Some(
        subc_protocol::tool_call::CallOrigin::new(
            Principal::Reserved {
                module_id: "thalamus-harness".into(),
            },
            "runner-original",
        )
        .with_schema_pin(pin.clone()),
    );
    let ledger = crate::subc::tool_provider::LedgerEdge::key(&route, "forwarder-key");
    register(&ledger, &route, &call);
    reply(&ledger, false, false, None);
    let writes = publications();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].identity.runner,
        Principal::Reserved {
            module_id: "thalamus-harness".into()
        }
    );
    assert_eq!(writes[0].identity.call_key, "runner-original");
    assert_eq!(writes[0].identity.schema_pin, pin);
}

#[test]
fn incomplete_origins_and_basal_inner_calls_without_origin_write_nothing() {
    let f = fixture("edit", "display-origin-rejections");
    let route = runner_route(&f, "basal");
    let pin = f.capture.lock().unwrap().identity.schema_pin.clone();
    let mut call = subc_protocol::tool_call::ToolCallRequest::new("edit", json!({}));
    call.call_key = Some("outer".into());
    call.schema_pin = Some(pin.clone());
    let ledger = crate::subc::tool_provider::LedgerEdge::key(&route, "outer");
    register(&ledger, &route, &call);
    assert!(!CALLS.lock().unwrap().contains_key(&key(&ledger)));
    call.origin = Some(subc_protocol::tool_call::CallOrigin::new(
        Principal::Reserved {
            module_id: "broca".into(),
        },
        "original",
    ));
    register(&ledger, &route, &call);
    assert!(!CALLS.lock().unwrap().contains_key(&key(&ledger)));
    call.origin = Some(
        subc_protocol::tool_call::CallOrigin::new(
            Principal::Reserved {
                module_id: "broca".into(),
            },
            "",
        )
        .with_schema_pin(pin.clone()),
    );
    register(&ledger, &route, &call);
    assert!(!CALLS.lock().unwrap().contains_key(&key(&ledger)));
    let missing_key = json!({"name":"edit","arguments":{},"call_key":"outer","schema_pin":pin,"origin":{"carrier":{"kind":"reserved","module_id":"broca"},"schema_pin":pin}});
    assert!(
        serde_json::from_value::<subc_protocol::tool_call::ToolCallRequest>(missing_key).is_err()
    );
    call.origin = Some(
        subc_protocol::tool_call::CallOrigin::new(
            Principal::Reserved {
                module_id: "broca".into(),
            },
            "original",
        )
        .with_schema_pin(pin),
    );
    call.call_key = None;
    register(&ledger, &route, &call);
    assert!(
        !CALLS.lock().unwrap().contains_key(&key(&ledger)),
        "origin-only calls remain display-free without an outer replay row"
    );
    assert!(publications().is_empty());
}

#[test]
fn running_hold_without_a_person_wait_omits_held_ms() {
    let f = fixture("bash", "display-running-held");
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    let mut running = task();
    running.status = BgTaskStatus::Running;
    bash_reply(&mut display, bash_bodies(&running, Some(0), None), true);
    reply(&f.key, true, false, Some("running"));
    terminal(&f, &mut display, BgTaskStatus::Completed, Some(0));
    let writes = publications();
    let completed = writes
        .iter()
        .find(|write| write.kind == DisplayKind::Completion)
        .unwrap();
    assert!(completed.body.get("heldMs").is_none());
}

#[test]
fn killed_without_a_confirmed_provider_stop_has_no_completion() {
    let f = fixture("bash", "display-kill-without-proof");
    held(&f);
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    let mut metadata = task();
    metadata.status = BgTaskStatus::Running;
    bash_reply(&mut display, bash_bodies(&metadata, Some(0), None), true);
    reply(&f.key, false, false, None);
    metadata.status = BgTaskStatus::Killed;
    metadata.group_kill_sent = false;
    bash_terminal(
        &display,
        bash_bodies(&metadata, Some(0), None),
        "bash-demo1",
        Some(10),
    );
    assert_eq!(publications().len(), 1);
}

#[test]
fn person_wait_ends_at_approval_before_the_executor_queue() {
    let f = fixture("edit", "display-person-wait");
    held(&f);
    person_answered(&f.key);
    let person_ms = f.capture.lock().unwrap().held_ms.unwrap();
    assert!(person_ms >= 2000);
    assert!(f.capture.lock().unwrap().held_at.is_none());
    let _active = enter(Some(&f.key));
    assert_eq!(f.capture.lock().unwrap().held_ms, Some(person_ms));
    reply(&f.key, true, false, Some("consent"));
    f.capture.lock().unwrap().held_at = Some(Instant::now() - Duration::from_secs(1));
    person_answered(&f.key);
    assert!(f.capture.lock().unwrap().held_ms.unwrap() >= person_ms + 1000);
    assert_eq!(
        publications().len(),
        1,
        "additional person waits must not replace the record"
    );
}

#[test]
fn handler_duration_is_frozen_before_reply_queueing() {
    let f = fixture("edit", "display-handler-duration");
    let _active = enter(Some(&f.key));
    f.capture.lock().unwrap().began = Some(Instant::now() - Duration::from_millis(12));
    handler_ready(
        Some(&f.key),
        &crate::protocol::Response::success("test", json!({})),
    );
    let processing = f.capture.lock().unwrap().processing_ms;
    assert!(processing >= 12);
    assert!(f.capture.lock().unwrap().began.is_none());
    reply(&f.key, false, false, None);
    assert_eq!(publications()[0].body["durationMs"], processing);
}

#[test]
fn error_records_keep_valid_reason_codes_without_copying_error_text() {
    for (name, reason, expected) in [
        ("display-error-code", "syntax_error", "syntax_error"),
        ("display-error-text", "private error text", "failed"),
    ] {
        let f = fixture("edit", name);
        reply(&f.key, false, true, Some(reason));
        let writes = publications();
        assert_eq!(writes[0].body["reason"], expected);
        assert!(!serde_json::to_string(&writes[0].body)
            .unwrap()
            .contains("private error text"));
    }
}

#[test]
fn file_facts_are_frozen_on_the_executor_before_the_reply_is_queued() {
    let f = fixture("edit", "display-frozen-files");
    let _active = enter(Some(&f.key));
    let path = f._dir.path().join("a.txt");
    std::fs::write(&path, "new\n").unwrap();
    file(
        path.to_str().unwrap(),
        None,
        Some("old\n"),
        Some("new\n"),
        "modified",
    );
    handler_ready(
        Some(&f.key),
        &crate::protocol::Response::success("test", json!({})),
    );
    f.capture.lock().unwrap().files.clear();
    reply(&f.key, false, false, None);
    let writes = publications();
    assert_eq!(writes[0].body["fileCount"], 1);
    assert_eq!(writes[0].body["path"], "a.txt");
}

#[test]
fn a_failed_task_without_exit_proof_does_not_claim_a_process_exit() {
    let mut metadata = task();
    metadata.status = BgTaskStatus::Failed;
    metadata.exit_code = None;
    let record = bash_bodies(&metadata, Some(0), None).facts;
    assert_eq!(record["outcome"], "error");
    assert!(record.get("exitCode").is_none());
    assert!(record.get("endReason").is_none());
}

#[test]
fn raced_terminal_snapshot_waits_for_the_persisted_completion_claim() {
    let f = fixture("bash", "display-terminal-claim-race");
    held(&f);
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    terminal(&f, &mut display, BgTaskStatus::Completed, Some(0));
    let mut running = task();
    running.status = BgTaskStatus::Running;
    bash_reply(&mut display, bash_bodies(&running, Some(0), None), true);
    reply(&f.key, false, false, None);
    assert_eq!(
        publications().len(),
        1,
        "cached terminal facts alone must not bypass the durable once-only marker"
    );
    terminal(&f, &mut display, BgTaskStatus::Completed, Some(0));
    terminal(&f, &mut display, BgTaskStatus::Completed, Some(0));
    assert_eq!(
        publications()
            .iter()
            .filter(|write| write.kind == DisplayKind::Completion)
            .count(),
        1
    );
}

#[test]
fn a_raced_exit_cannot_replace_the_original_launch_snapshot() {
    let f = fixture("bash", "display-frozen-launch");
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    let mut running = task();
    running.status = BgTaskStatus::Running;
    bash_reply(&mut display, bash_bodies(&running, Some(0), None), true);
    terminal(&f, &mut display, BgTaskStatus::Completed, Some(0));
    assert!(publications().is_empty());
    reply(&f.key, false, false, None);
    let writes = publications();
    let record = writes
        .iter()
        .find(|write| write.kind == DisplayKind::Record)
        .unwrap();
    let completion = writes
        .iter()
        .find(|write| write.kind == DisplayKind::Completion)
        .unwrap();
    assert_eq!(record.body["phase"], "background_started");
    assert_eq!(record.body["outputBytes"], 0);
    assert_eq!(completion.body["outputBytes"], 3);
}

#[test]
fn a_handoff_after_exit_publishes_launch_before_completion() {
    let f = fixture("bash", "display-handoff-after-exit");
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    terminal(&f, &mut display, BgTaskStatus::Completed, Some(0));
    let mut metadata = task();
    metadata.status = BgTaskStatus::Completed;
    metadata.exit_code = Some(0);
    let foreground = terminal_bodies(&metadata, "ok\n", "");
    let mut handoff = foreground.clone();
    handoff.facts["taskId"] = json!(metadata.task_id);
    bash_reply(&mut display, foreground.clone(), false);
    bash_reply(&mut display, handoff, true);
    let mut losing_poll = current_task().unwrap();
    bash_reply(&mut losing_poll, foreground, false);
    terminal(&f, &mut display, BgTaskStatus::Completed, Some(0));
    assert!(publications().is_empty());

    reply(&f.key, false, false, None);
    let writes = publications();
    assert_eq!(writes.len(), 3);
    assert_eq!(writes[0].kind, DisplayKind::Record);
    assert_eq!(writes[0].body["phase"], "background_started");
    assert_eq!(writes[0].body["taskId"], metadata.task_id);
    assert!(writes[0].body.get("exitCode").is_none());
    assert_eq!(writes[2].kind, DisplayKind::Completion);
    assert_eq!(writes[2].body["phase"], "background_finished");
    assert_eq!(writes[2].body["taskId"], metadata.task_id);
    assert_eq!(writes[2].body["exitCode"], 0);
}

#[test]
fn a_running_hold_preserves_observed_remote_execution() {
    let f = fixture("bash", "display-remote-running-hold");
    let _active = enter(Some(&f.key));
    let mut display = current_task().unwrap();
    let mut metadata = task();
    metadata.status = BgTaskStatus::Running;
    metadata.remote = Some(
        serde_json::from_value(json!({
            "harness":"h", "session":"s", "stdout_len":0, "stderr_len":0,
            "cancel_requested":false, "accepted":true, "accepted_platform":"linux"
        }))
        .unwrap(),
    );
    bash_reply(&mut display, bash_bodies(&metadata, Some(0), None), true);
    reply(&f.key, true, false, Some("running"));
    let writes = publications();
    assert_eq!(writes[0].body["execution"], "remote");
    assert_eq!(writes[0].body["target"], "linux");
    assert!(writes[0].body.get("endReason").is_none());
}

pub(super) fn test_writer(database: PathBuf) -> Writer {
    let (wake, _receiver) = tokio::sync::mpsc::channel(1);
    Writer {
        outbox: parking_lot::Mutex::new(Outbox::new()),
        wake,
        limits: parking_lot::Mutex::new(outbox::ceilings()),
        store: store::Store::new(crate::test_app(), database),
    }
}

#[tokio::test]
async fn display_read_restart_reopens_identical_frozen_bytes_and_preserves_reader_denial() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let now = Instant::now();
    let (id, expected) = {
        let mut outbox = writer.outbox.lock();
        assert!(outbox.admit(
            Identity {
                runner: Principal::Reserved {
                    module_id: "runner".into()
                },
                call_key: "restart:call".into(),
                schema_pin: "pin:1".into(),
            },
            DisplayKind::Detail,
            json!({"nested":{"text":"original output: é \\n", "number":1.5},"rows":[1,2,3]}),
            &outbox::ceilings(),
            now,
        ));
        let id = outbox.reads.due(now).unwrap();
        let bytes = outbox.reads.read(&id, now).unwrap();
        (id, bytes)
    };
    announce_retained(&writer, id.clone(), expected.clone(), async {
        // The bus may expose the wake immediately: its first observer must
        // already be able to fetch the committed, byte-identical pull reply.
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (bytes, ack): (Vec<u8>, Option<i64>) = conn
            .query_row(
                "SELECT pull_bytes,wake_acked_at_ms FROM display_records WHERE record_id=?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(bytes, expected);
        assert_eq!(ack, None);
        Ok(())
    })
    .await
    .unwrap();
    writer.outbox.lock().reads.published(&id, true, now);
    writer.store.stop();
    drop(writer);
    let reopened = crate::db::open(&path).unwrap();
    let ack: i64 = reopened
        .query_row(
            "SELECT wake_acked_at_ms FROM display_records WHERE record_id=?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    drop(reopened);
    // A fresh service has no process-local copies or replay queue.
    let restarted = test_writer(path);
    assert!(restarted.outbox.lock().reads.read(&id, now).is_none());
    let reader = Principal::Reserved {
        module_id: "reader".into(),
    };
    let args = json!({"record_id":id});
    assert_eq!(
        read_for_reader(
            &restarted,
            Some(&reader),
            Some("reader"),
            args.clone(),
            now,
            ack + 600_000
        )
        .await
        .unwrap(),
        expected
    );
    assert_eq!(
        read_for_reader(
            &restarted,
            Some(&reader),
            Some("reader"),
            args.clone(),
            now,
            ack + 600_001
        )
        .await
        .unwrap_err()
        .code,
        cortexkit_role_tool_display::DISPLAY_RECORD_UNKNOWN
    );
    let other = Principal::Reserved {
        module_id: "other".into(),
    };
    for principal in [&other, &Principal::Direct, &Principal::Unverified] {
        assert_eq!(
            read_for_reader(
                &restarted,
                Some(principal),
                Some("reader"),
                args.clone(),
                now,
                ack + 1
            )
            .await
            .unwrap_err()
            .code,
            cortexkit_role_tool_display::DISPLAY_READ_DENIED
        );
    }
    assert_eq!(
        read_for_reader(&restarted, Some(&reader), None, args, now, ack + 1)
            .await
            .unwrap_err(),
        cortexkit_role_tool_display::not_ready()
    );
}

#[tokio::test]
async fn display_read_memory_hit_never_opens_the_store() {
    let dir = tempfile::tempdir().unwrap();
    // A directory cannot be opened as a SQLite database. A memory hit must
    // still succeed, without depending on the durable fallback's availability.
    let writer = test_writer(dir.path().to_path_buf());
    let now = Instant::now();
    let (id, bytes) = {
        let mut outbox = writer.outbox.lock();
        assert!(outbox.admit(
            Identity {
                runner: Principal::Reserved {
                    module_id: "runner".into()
                },
                call_key: "memory:call".into(),
                schema_pin: "pin:1".into()
            },
            DisplayKind::Record,
            json!({"durationMs":1,"outcome":"success"}),
            &outbox::ceilings(),
            now
        ));
        let id = outbox.reads.due(now).unwrap();
        let bytes = outbox.reads.read(&id, now).unwrap();
        (id, bytes)
    };
    let reader = Principal::Reserved {
        module_id: "reader".into(),
    };
    assert_eq!(
        read_for_reader(
            &writer,
            Some(&reader),
            Some("reader"),
            json!({"record_id":id}),
            now,
            0
        )
        .await
        .unwrap(),
        bytes
    );
}

#[tokio::test]
async fn display_read_protected_capacity_retries_past_eight_deferrals_then_announces() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let now = crate::db::display_records::now_ms();
    let conn = crate::db::open(&path).unwrap();
    for index in 0..crate::db::display_records::test_support::MAX_RECORDS {
        assert!(crate::db::display_records::persist(
            &conn,
            &format!("protected:{index}"),
            b"first",
            now
        )
        .unwrap());
    }
    drop(conn);
    let writer = test_writer(path.clone());
    let at = Instant::now();
    let (id, bytes) = {
        let mut outbox = writer.outbox.lock();
        assert!(outbox.admit(
            Identity {
                runner: Principal::Reserved {
                    module_id: "runner".into()
                },
                call_key: "deferred:call".into(),
                schema_pin: "pin:1".into()
            },
            DisplayKind::Record,
            json!({"durationMs":1,"outcome":"success"}),
            &outbox::ceilings(),
            at
        ));
        let id = outbox.reads.due(at).unwrap();
        let bytes = outbox.reads.read(&id, at).unwrap();
        (id, bytes)
    };
    let published = std::sync::atomic::AtomicUsize::new(0);
    let mut retry_at = at;
    for _ in 0..12 {
        assert_eq!(writer.outbox.lock().reads.due(retry_at), Some(id.clone()));
        let result = announce_retained(&writer, id.clone(), bytes.clone(), async {
            published.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        })
        .await;
        assert_eq!(result, Err("display_store_deferred"));
        // Use the same wake-only completion path as the bus publisher; it
        // reschedules the read copy without spending a push delivery attempt.
        writer
            .outbox
            .lock()
            .reads
            .published(&id, result.is_ok(), retry_at);
        retry_at += Duration::from_secs(60);
    }
    assert_eq!(published.load(std::sync::atomic::Ordering::Relaxed), 0);
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM display_records", [], |row| {
            aft_base::private_storage::sqlite_integer::read_usize(row, 0)
        })
        .unwrap(),
        crate::db::display_records::test_support::MAX_RECORDS
    );
    assert!(crate::db::display_records::read(&conn, &id, now)
        .unwrap()
        .is_none());
    // Let exactly one protected row expire; every other row is still protected.
    crate::db::display_records::acknowledged(
        &conn,
        "protected:0",
        crate::db::display_records::now_ms() - 600_001,
    )
    .unwrap();
    drop(conn);
    assert_eq!(writer.outbox.lock().reads.due(retry_at), Some(id.clone()));
    let result = announce_retained(&writer, id.clone(), bytes.clone(), async {
        published.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    })
    .await;
    assert_eq!(result, Ok(()));
    writer
        .outbox
        .lock()
        .reads
        .published(&id, result.is_ok(), retry_at);
    assert_eq!(published.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(writer.outbox.lock().reads.due(retry_at).is_none());
    let push = writer.outbox.lock().pop_due(retry_at).unwrap();
    assert_eq!(
        push.attempts, 0,
        "wake deferrals never consume push attempts"
    );
    let conn = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        crate::db::display_records::read(&conn, &id, crate::db::display_records::now_ms()).unwrap(),
        Some(bytes)
    );
}

/// The records whose accepted wake the database shows.
fn acknowledged_records(path: &std::path::Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut select = conn
        .prepare(
            "SELECT record_id FROM display_records WHERE wake_acked_at_ms IS NOT NULL ORDER BY 1",
        )
        .unwrap();
    let ids = select
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>();
    ids.unwrap()
}

async fn announce_accepted(writer: &Writer, id: &str) {
    announce_retained(writer, id.into(), b"frozen".to_vec(), async { Ok(()) })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn accepted_wakes_are_written_together_at_64_or_after_a_second() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    for index in 0..63 {
        announce_accepted(&writer, &format!("record:{index}")).await;
    }
    assert!(acknowledged_records(&path).is_empty());
    announce_accepted(&writer, "record:63").await;
    assert_eq!(acknowledged_records(&path).len(), 64);

    tokio::time::sleep(Duration::from_secs(2)).await;
    announce_accepted(&writer, "single").await;
    assert_eq!(acknowledged_records(&path).len(), 64);
    // Paused time moves on only while no database job runs, so the second
    // sleep ends after the write that the first one started.
    tokio::time::sleep(Duration::from_secs(1)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(acknowledged_records(&path).len(), 65);
}

/// A record announced again waits for its new wake. An acceptance collected
/// for the earlier one must not shorten that.
#[tokio::test(start_paused = true)]
async fn a_collected_acceptance_is_dropped_when_the_record_is_announced_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    announce_accepted(&writer, "again").await;
    announce_accepted(&writer, "once").await;
    announce_retained(&writer, "again".into(), b"frozen".to_vec(), async {
        Err("display_bus_timeout")
    })
    .await
    .unwrap_err();
    writer.store.stop();
    assert_eq!(acknowledged_records(&path), ["once"]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_writes_collected_acceptances_and_later_ones_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    announce_accepted(&writer, "a").await;
    assert!(acknowledged_records(&path).is_empty());
    writer.store.stop();
    assert_eq!(acknowledged_records(&path), ["a"]);
    announce_accepted(&writer, "b").await;
    assert_eq!(acknowledged_records(&path), ["a", "b"]);
}

/// A notice is published again while the database shows its wake as pending.
#[tokio::test(start_paused = true)]
async fn an_accepted_notice_is_written_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let id = format!("{}x", crate::db::display_records::AWAITED_NOTICE_PREFIX);
    announce_accepted(&writer, &id).await;
    assert_eq!(acknowledged_records(&path), [id]);
}

#[tokio::test]
async fn display_read_uncertain_publish_keeps_an_unacked_durable_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    assert_eq!(
        announce_retained(&writer, "uncertain".into(), b"frozen".to_vec(), async {
            Err("display_bus_timeout")
        })
        .await,
        Err("display_bus_timeout")
    );
    let conn = rusqlite::Connection::open(path).unwrap();
    let (attempt, ack): (i64, Option<i64>) = conn.query_row("SELECT announced_at_ms,wake_acked_at_ms FROM display_records WHERE record_id='uncertain'", [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
    assert_eq!(ack, None);
    assert_eq!(
        crate::db::display_records::read(&conn, "uncertain", attempt + 600_001).unwrap(),
        Some(b"frozen".to_vec())
    );
}
