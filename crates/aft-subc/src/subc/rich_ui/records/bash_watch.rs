use super::{fields, registry::Build};
use aft_tools::capture::Facts;
use cortexkit_role_tool_display::{canonical_body, FieldKind, RecordSchema};
use serde_json::{json, Map, Value};

pub(super) fn schema() -> RecordSchema {
    RecordSchema::new(
        "aft/bash-watch/1",
        1,
        [
            ("taskId", FieldKind::Id),
            ("description", FieldKind::Label),
            ("command", FieldKind::Label),
            ("state", FieldKind::Code),
            ("exitCode", FieldKind::Integer),
            ("startedAtMs", FieldKind::Timestamp),
            ("finishedAtMs", FieldKind::Timestamp),
            ("watchEnd", FieldKind::Code),
            ("coverage", FieldKind::Code),
            ("scanIncompleteReason", FieldKind::Code),
        ]
        .into_iter()
        .map(|(name, kind)| (name.into(), kind))
        .collect(),
    )
}

pub(super) fn build(input: Build<'_>) -> Option<Value> {
    if input.error {
        return input.stub();
    }
    let Some(Facts::BashWatch(facts)) = input.facts else {
        return None;
    };
    let body = input.body.as_object_mut()?;
    let task_id = json!(facts.task_id);
    if FieldKind::Id.validate_scalar(&task_id) {
        body.insert("taskId".into(), task_id);
    }
    body.insert("state".into(), json!(facts.state));
    if let Some(description) = facts.description {
        body.insert("description".into(), json!(description));
    }
    fields::insert_command(body, facts.record_command);
    if let Some(code) = facts.exit_code {
        body.insert("exitCode".into(), json!(code));
    }
    for (name, value) in [
        ("startedAtMs", Some(facts.started_at)),
        ("finishedAtMs", facts.finished_at),
    ] {
        if let Some(value) = value.and_then(|value| i64::try_from(value).ok()) {
            body.insert(name.into(), json!(value));
        }
    }
    body.insert("watchEnd".into(), json!(facts.watch_end));
    body.insert(
        "coverage".into(),
        json!(if facts.scan_incomplete {
            "incomplete"
        } else {
            "complete"
        }),
    );
    if facts.output_dropped {
        body.insert("scanIncompleteReason".into(), json!("output_dropped"));
    }

    let leaving = fields::fit_record(body);
    let mut detail = fields::move_record_fields(Map::new(), leaving.clone(), input.detail_limit)?;
    if let Some(command) = facts.command {
        detail.insert("command".into(), json!(command));
    }
    if let Some(matched) = facts.matched {
        detail.insert("match".into(), json!(matched.text));
        detail.insert("matchOffset".into(), json!(matched.offset));
        if let Some(stream) = matched.stream {
            detail.insert("matchStream".into(), json!(stream));
        }
    }
    let mut omitted = usize::from(facts.command_omitted);
    loop {
        if omitted != 0 {
            detail.insert("truncated".into(), json!(true));
            detail.insert("omittedItems".into(), json!(omitted));
        }
        if canonical_body(&detail).is_ok_and(|bytes| bytes.len() <= input.detail_limit) {
            return Some(Value::Object(detail));
        }
        // The text and its location are useful only together. Keep the
        // command and any moved description before keeping match output.
        if detail.remove("match").is_some() {
            detail.remove("matchOffset");
            detail.remove("matchStream");
        } else if detail.remove("command").is_none() {
            // Rebudget the description with the result omission marks in place.
            let marks = super::object(json!({"truncated":true,"omittedItems":omitted}));
            return fields::move_record_fields(marks, leaving, input.detail_limit)
                .map(Value::Object);
        }
        omitted += 1;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::bash_background::persistence::{create_task_layout, write_task_at, PersistedTask};
    use crate::blocking_wait::ReplyBudget;
    use crate::commands::bash_watch::handle_deferred_yieldable;
    use crate::config::Config;
    use crate::context::AppContext;
    use crate::db::call_ledger::Key;
    use crate::pending_response::DeferredResponseWake;
    use crate::protocol::{BgTaskStatus, RawRequest, Response};
    use crate::sandbox_spawn::with_authenticated_principal;
    use crate::subc::rich_ui::display::{self, RoutedTestSink};
    use crate::subc::{self, RouteIdentity};
    use aft_engine::test_bridge::bash_remote::ReplyBudgetTestExt as _;
    use cortexkit_role_tool_display::{
        schema::{validate_detail, validate_record},
        validate_write, DisplayKind, DisplayWrite,
    };
    use std::{
        sync::{atomic::AtomicU64, Arc},
        time::{Duration, Instant},
    };
    use subc_protocol::tool_call::ToolCallRequest;

    const TASK: &str = "bash-0123456789abcdef";
    const COMMAND: &str = "exit 7";
    const DESCRIPTION: &str = "Check the fixture task";
    const MATCH: &str = "SWORD-LILAC-914";
    const OUTPUT: &str = "not part of the match: SWORD-LILAC-914, also not matched\n";
    static MATCH_ELAPSED_MS: AtomicU64 = AtomicU64::new(13);
    static EXPIRED_ELAPSED_MS: AtomicU64 = AtomicU64::new(1_000);

    // Legacy and tool-result/v1 use the same success body for this watch.
    const MATCH_GOLDEN: &str = r#"{"content":[{"type":"text","text":"Task bash-0123456789abcdef: failed (exit 7) 2s\nWaited 13ms (limit 1000ms); matched \"SWORD-LILAC-914\" in stdout at offset 23.\nnot part of the match: SWORD-LILAC-914, also not matched\n"}],"isError":false,"structuredContent":{"id":"watch-record","success":true,"task_id":"bash-0123456789abcdef","status":"failed","command":"exit 7","mode":"pipes","started_at":1000,"duration_ms":2000,"exit_code":7,"child_pid":null,"workdir":"<fixture-root>","output_preview":"not part of the match: SWORD-LILAC-914, also not matched\n","output_truncated":false,"output_path":"<fixture-root>/storage/opencode/bash-tasks/6eeeb97809c2e467/bash-0123456789abcdef/io/stdout","stderr_path":"<fixture-root>/storage/opencode/bash-tasks/6eeeb97809c2e467/bash-0123456789abcdef/io/stderr","live_descendants":null,"live_descendants_unavailable":"not_checked","waited":{"reason":"matched","elapsed_ms":13,"limit_ms":1000,"match":"SWORD-LILAC-914","match_offset":23,"match_stream":"stdout"},"output":"Task bash-0123456789abcdef: failed (exit 7) 2s\nWaited 13ms (limit 1000ms); matched \"SWORD-LILAC-914\" in stdout at offset 23.\nnot part of the match: SWORD-LILAC-914, also not matched\n","text":"Task bash-0123456789abcdef: failed (exit 7) 2s\nWaited 13ms (limit 1000ms); matched \"SWORD-LILAC-914\" in stdout at offset 23.\nnot part of the match: SWORD-LILAC-914, also not matched\n"}}"#;
    const LEGACY_ERROR_GOLDEN: &str = r#"{"content":[{"type":"text","text":"background task not found: bash-0123456789abcdef. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`."}],"isError":true,"structuredContent":{"id":"watch-record","success":false,"code":"task_not_found","message":"background task not found: bash-0123456789abcdef. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`.","text":"background task not found: bash-0123456789abcdef. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`."}}"#;
    const NEGOTIATED_ERROR_GOLDEN: &str = r#"{"content":[{"type":"text","text":"background task not found: bash-0123456789abcdef. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`."}],"isError":true,"errorCode":"task_not_found","structuredContent":{"id":"watch-record","success":false,"code":"task_not_found","message":"background task not found: bash-0123456789abcdef. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`.","text":"background task not found: bash-0123456789abcdef. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`."}}"#;

    fn fixture() -> (tempfile::TempDir, RouteIdentity, Arc<AppContext>) {
        let (dir, root) = subc::test_support::test_root("display-bash-watch");
        let mut route = subc::test_support::route_identity(&root, "watch-record");
        let data = Arc::get_mut(&mut route.0).unwrap();
        data.role = subc::tool_provider::RouteRole::ToolProviderV1;
        let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut data.spawn_principal
        else {
            panic!("expected a bound route");
        };
        *principal_id = Some("reserved:broca".into());
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                project_root: Some(root.as_path().into()),
                storage_dir: Some(root.as_path().join("storage")),
                ..Config::default()
            },
        ));
        (dir, route, ctx)
    }

    fn persist_task(route: &RouteIdentity, ctx: &AppContext, terminal: bool) {
        with_authenticated_principal(route.spawn_principal.clone(), || {
            let project = route.root.as_path().to_path_buf();
            let storage = crate::bash_background::task_storage_dir(ctx);
            let resolved = create_task_layout(&storage, &route.session, TASK).unwrap();
            let mut metadata = PersistedTask::starting(
                TASK.into(),
                route.session.clone(),
                COMMAND.into(),
                project.clone(),
                Some(project),
                None,
                false,
                false,
            );
            metadata.started_at = 1_000;
            metadata.shell_call = Some(crate::bash_background::shell_metadata::ShellCall {
                description: Some(DESCRIPTION.into()),
                session: route.session.clone(),
                call_id: None,
                kind: "bash".into(),
            });
            if terminal {
                metadata.mark_terminal(BgTaskStatus::Failed, Some(7), None);
                metadata.finished_at = Some(3_000);
                metadata.duration_ms = Some(2_000);
                std::fs::write(&resolved.paths.exit, "7\n").unwrap();
            } else {
                metadata.status = BgTaskStatus::Running;
            }
            metadata.completion_has_secret_placeholders = Some(false);
            metadata.completion_has_env_secrets = Some(false);
            metadata.completion_has_non_ticket_env_secrets = Some(false);
            write_task_at(&resolved, &metadata).unwrap();
            std::fs::write(&resolved.paths.stdout, if terminal { OUTPUT } else { "" }).unwrap();
            std::fs::write(&resolved.paths.stderr, "").unwrap();
        });
    }

    async fn watch(
        route: &RouteIdentity,
        ctx: &Arc<AppContext>,
        session: &str,
        observation_only: bool,
        clock: &'static AtomicU64,
        key: Option<&Key>,
    ) -> Response {
        let wake = DeferredResponseWake::default();
        let request = RawRequest {
            id: "watch-record".into(),
            command: "bash_watch".into(),
            params: json!({"task_id":TASK,"pattern":MATCH,"timeout_ms":1_000}),
            lsp_hints: None,
            session_id: Some(session.into()),
        };
        let outcome = {
            let _wake = wake.install();
            let _display = display::enter(key);
            with_authenticated_principal(route.spawn_principal.clone(), || {
                let budget = ReplyBudget::from(Instant::now()).with_manual_clock(clock);
                handle_deferred_yieldable(
                    &request,
                    Arc::clone(ctx),
                    budget,
                    observation_only,
                    None,
                    None,
                )
            })
        };
        match outcome {
            crate::response_finalize::DispatchOutcome::Immediate(response) => response,
            crate::response_finalize::DispatchOutcome::Deferred(mut pending) => {
                tokio::time::timeout(Duration::from_secs(10), wake.notified())
                    .await
                    .unwrap();
                (pending.poll)(ctx).expect("reply queued before wake")
            }
        }
    }

    fn capture(route: &RouteIdentity, name: &str, limit: u64) -> (Key, RoutedTestSink) {
        let key = subc::tool_provider::LedgerEdge::key(route, name);
        let mut call = ToolCallRequest::new("bash_watch", json!({"taskId":TASK,"pattern":MATCH}));
        call.call_key = Some(name.into());
        call.schema_pin = Some(display::test_record_pin("bash_watch"));
        let sink = RoutedTestSink::observe(&key);
        display::with_detail_byte_limit_for_test(limit, || {
            display::with_test_resolver(|| display::register(&key, route, &call))
        });
        (key, sink)
    }

    fn validate(kind: DisplayKind, body: &Value, route: &RouteIdentity) {
        let object = body.as_object().unwrap();
        match kind {
            DisplayKind::Record => validate_record(object, &schema()).unwrap(),
            DisplayKind::Detail => validate_detail(object).unwrap(),
            _ => panic!("expected a record or detail"),
        }
        let write = DisplayWrite::new(
            subc_protocol::Principal::Direct,
            "watch-record",
            kind,
            &display::test_record_pin("bash_watch"),
            object.clone(),
        );
        let bytes = validate_write(&write, &super::super::super::outbox::ceilings()).unwrap();
        assert_eq!(bytes, canonical_body(object).unwrap());
        assert!(!body
            .to_string()
            .contains(route.root.as_path().to_str().unwrap()));
    }

    fn bodies(
        key: &Key,
        route: &RouteIdentity,
        sink: &mut RoutedTestSink,
        limit: usize,
    ) -> (Value, Value) {
        display::reply(key, false, false, None);
        let (kind, record) = sink.try_next_write().expect("watch record");
        assert_eq!(kind, DisplayKind::Record);
        let (kind, detail) = sink.try_next_write().expect("watch detail");
        assert_eq!(kind, DisplayKind::Detail);
        assert!(sink.try_next_write().is_none());
        validate(DisplayKind::Record, &record, route);
        validate(DisplayKind::Detail, &detail, route);
        assert_eq!(
            super::super::cut_detail(detail.clone(), limit),
            Some(detail.clone())
        );
        (record, detail)
    }

    fn wire_bodies(route: &RouteIdentity, response: Response) -> [String; 2] {
        let result = crate::run_tool_call::finish_tool_call_response(
            "bash_watch",
            &Default::default(),
            response,
            false,
            None,
            None,
        );
        [false, true].map(|tool_result_body| {
            let mut policy = subc::wire::ToolResponsePolicy::for_retention();
            policy.tool_result_body = tool_result_body;
            let mut outgoing = subc::wire::build_tool_response_frame(
                subc_protocol::PROTOCOL_VERSION,
                subc::route_key(7, 3),
                42,
                subc::control_flags(),
                &result,
                policy,
            )
            .unwrap();
            outgoing.project_tool_result().unwrap();
            String::from_utf8(outgoing.frame.body)
                .unwrap()
                .replace(route.root.as_path().to_str().unwrap(), "<fixture-root>")
        })
    }

    #[tokio::test]
    async fn bash_watch_reply_golden() {
        let (_dir, route, ctx) = fixture();
        persist_task(&route, &ctx, true);
        let (key, mut sink) = capture(&route, "matched-watch", 256);
        let response = watch(
            &route,
            &ctx,
            &route.session,
            false,
            &MATCH_ELAPSED_MS,
            Some(&key),
        )
        .await;
        assert!(response.success, "{response:?}");
        assert_eq!(wire_bodies(&route, response), [MATCH_GOLDEN; 2]);
        let (record, detail) = bodies(&key, &route, &mut sink, 256);
        assert_eq!(record["taskId"], TASK);
        assert_eq!(record["description"], DESCRIPTION);
        assert_eq!(record["command"], COMMAND);
        assert_eq!(record["state"], "failed");
        assert_eq!(record["exitCode"], 7);
        assert_eq!(record["startedAtMs"], 1_000);
        assert_eq!(record["finishedAtMs"], 3_000);
        assert_eq!(record["watchEnd"], "matched");
        assert_eq!(record["coverage"], "complete");
        assert_eq!(
            detail,
            json!({"command":COMMAND,"match":MATCH,"matchOffset":23,"matchStream":"stdout"})
        );

        let (key, mut sink) = capture(&route, "foreign-watch", 256);
        let response = watch(
            &route,
            &ctx,
            "other-session",
            true,
            &MATCH_ELAPSED_MS,
            Some(&key),
        )
        .await;
        assert!(!response.success, "{response:?}");
        assert_eq!(
            wire_bodies(&route, response),
            [LEGACY_ERROR_GOLDEN, NEGOTIATED_ERROR_GOLDEN]
        );
        {
            let _display = display::enter(Some(&key));
            assert!(aft_tools::capture::current().unwrap().take().is_none());
        }
        display::reply(&key, false, true, Some("task_not_found"));
        let (kind, record) = sink.try_next_write().expect("watch error record");
        assert_eq!(kind, DisplayKind::Record);
        assert!(
            sink.try_next_write().is_none(),
            "errors must not publish a detail"
        );
        validate(DisplayKind::Record, &record, &route);
        assert_eq!(record["outcome"], "error");
        for field in [
            "taskId",
            "state",
            "description",
            "command",
            "watchEnd",
            "match",
        ] {
            assert!(record.get(field).is_none(), "{record}");
        }
    }

    #[tokio::test]
    async fn bash_watch_running_task_reaches_its_wait_limit() {
        let (_dir, route, ctx) = fixture();
        persist_task(&route, &ctx, false);
        let (key, mut sink) = capture(&route, "timeout-watch", 256);
        let response = watch(
            &route,
            &ctx,
            &route.session,
            true,
            &EXPIRED_ELAPSED_MS,
            Some(&key),
        )
        .await;
        assert!(response.success, "{response:?}");
        let (record, detail) = bodies(&key, &route, &mut sink, 256);
        assert_eq!(record["state"], "running");
        assert_eq!(record["watchEnd"], "wait_timeout");
        assert!(record.get("exitCode").is_none());
        assert!(record.get("finishedAtMs").is_none());
        assert!(detail.get("match").is_none());
    }

    #[test]
    fn bash_watch_cap_and_detail_budget_are_separate() {
        use aft_tools::capture::BashWatchFacts;
        let (_dir, route, _) = fixture();
        let mut record = json!({"outcome":"success","durationMs":25});
        let detail = build(Build {
            body: &mut record,
            arguments: &Value::Null,
            root: route.root.as_path(),
            facts: Some(Facts::BashWatch(BashWatchFacts {
                task_id: TASK.into(),
                description: None,
                state: BgTaskStatus::Completed,
                exit_code: Some(0),
                started_at: 1_000,
                finished_at: Some(3_000),
                watch_end: "finished",
                scan_incomplete: true,
                output_dropped: true,
                command: Some("printf '🦀\\n'".repeat(10)),
                command_omitted: false,
                record_command: None,
                matched: None,
            })),
            detail_limit: 64,
            error: false,
            consent_denied: false,
        })
        .unwrap();
        assert_eq!(record["watchEnd"], "finished");
        assert_eq!(record["coverage"], "incomplete");
        assert_eq!(record["scanIncompleteReason"], "output_dropped");
        assert_eq!(detail, json!({"truncated":true,"omittedItems":1}));
        validate(DisplayKind::Record, &record, &route);
        validate(DisplayKind::Detail, &detail, &route);
        assert_eq!(super::super::cut_detail(detail.clone(), 64), Some(detail));
    }
}
