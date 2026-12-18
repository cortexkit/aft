use super::{fields, registry::Build};
use crate::protocol::BgTaskStatus;
use aft_tools::capture::Facts;
use cortexkit_role_tool_display::{canonical_body, FieldKind, RecordSchema};
use serde_json::{json, Map, Value};

pub(super) fn schema() -> RecordSchema {
    RecordSchema::new(
        "aft/bash-kill/1",
        1,
        [
            ("taskId".into(), FieldKind::Id),
            ("description".into(), FieldKind::Label),
            ("command".into(), FieldKind::Label),
            ("state".into(), FieldKind::Code),
            ("exitCode".into(), FieldKind::Integer),
            ("startedAtMs".into(), FieldKind::Integer),
            ("finishedAtMs".into(), FieldKind::Integer),
            ("killResult".into(), FieldKind::Code),
        ]
        .into(),
    )
}

pub(super) fn build(input: Build<'_>) -> Option<Value> {
    if input.error {
        if input.consent_denied {
            input.body["reason"] = json!("consent");
        }
        let args = input.arguments.get("params").unwrap_or(input.arguments);
        if let Some(id) = args.get("taskId").or_else(|| args.get("task_id")) {
            if FieldKind::Id.validate_scalar(id) {
                input.body["taskId"] = id.clone();
            }
        }
        return None;
    }

    let Some(Facts::BashKill(facts)) = input.facts else {
        return (input.detail_limit >= 2).then(|| json!({}));
    };
    let id = json!(facts.task_id);
    if FieldKind::Id.validate_scalar(&id) {
        input.body["taskId"] = id;
    }
    input.body["state"] = json!(facts.state);
    input.body["startedAtMs"] = json!(facts.started_at);
    if let Some(code) = facts.exit_code {
        input.body["exitCode"] = json!(code);
    }
    if let Some(time) = facts.finished_at {
        input.body["finishedAtMs"] = json!(time);
    }
    let kill_result = match facts.state {
        BgTaskStatus::Killed => Some("stopped"),
        BgTaskStatus::FateUnknown => Some("fate_unknown"),
        status if status.is_terminal() => Some("already_finished"),
        _ => None,
    };
    if let Some(result) = kill_result {
        input.body["killResult"] = json!(result);
    }
    if let Some(description) = facts.description {
        input.body["description"] = Value::String(description);
    }
    fields::insert_command(
        input.body.as_object_mut().unwrap(),
        aft_tools::capture::record_command(facts.command.as_deref()),
    );
    let leaving = fields::fit_record(input.body.as_object_mut().unwrap());
    let detail = fields::move_record_fields(Map::new(), leaving, input.detail_limit)?;
    if let Some(command) = facts.command {
        return with_command(detail, command, input.detail_limit).map(Value::Object);
    }
    Some(Value::Object(detail))
}

fn with_command(
    mut detail: Map<String, Value>,
    command: String,
    limit: usize,
) -> Option<Map<String, Value>> {
    let fits = |detail: &Map<String, Value>| {
        canonical_body(detail).is_ok_and(|bytes| bytes.len() <= limit)
    };
    let bytes = command.len();
    if bytes <= limit {
        detail.insert("command".into(), Value::String(command));
        if fits(&detail) {
            return Some(detail);
        }
        detail.remove("command");
    }
    // A clipped command can read like a different command. Omit it whole.
    detail.insert("truncated".into(), json!(true));
    detail.insert("omittedBytes".into(), json!(bytes));
    detail.insert("omittedItems".into(), json!(1));
    if fits(&detail) {
        return Some(detail);
    }
    // Reserve room for the cut marker even if the moved description no longer fits.
    let description = detail.remove("description")?;
    detail.remove("recordMoved");
    fields::move_record_fields(detail, vec![("description", description)], limit)
}

#[cfg(test)]
mod builder_tests {
    use super::*;
    use aft_tools::capture::BashKillFacts;
    use cortexkit_role_tool_display::{
        schema::{validate_detail, validate_record},
        validate_write, DisplayKind, DisplayWrite,
    };
    use std::path::Path;

    pub(super) fn validate(kind: DisplayKind, body: &Value) {
        let body = body.as_object().unwrap();
        match kind {
            DisplayKind::Record => validate_record(body, &schema()).unwrap(),
            DisplayKind::Detail => validate_detail(body).unwrap(),
            _ => panic!("expected a record or detail"),
        }
        let write = DisplayWrite::new(
            subc_protocol::Principal::Direct,
            "kill-test",
            kind,
            &crate::subc::rich_ui::display::test_record_pin("bash_kill"),
            body.clone(),
        );
        assert_eq!(
            validate_write(&write, &crate::subc::rich_ui::outbox::ceilings()).unwrap(),
            canonical_body(body).unwrap()
        );
    }

    fn build_body(facts: BashKillFacts, detail_limit: usize) -> (Value, Option<Value>) {
        let mut body = json!({"outcome":"success", "durationMs":2});
        let detail = build(Build {
            body: &mut body,
            arguments: &json!({}),
            root: Path::new("."),
            facts: Some(Facts::BashKill(facts)),
            detail_limit,
            error: false,
            consent_denied: false,
        });
        validate(DisplayKind::Record, &body);
        if let Some(detail) = &detail {
            validate(DisplayKind::Detail, detail);
            assert_eq!(
                super::super::cut_detail(detail.clone(), detail_limit).as_ref(),
                Some(detail)
            );
        }
        (body, detail)
    }

    fn task(state: BgTaskStatus) -> BashKillFacts {
        BashKillFacts {
            task_id: "bash-5294f850dad78cb2".into(),
            exit_code: state.is_terminal().then_some(7),
            started_at: 300,
            finished_at: state.is_terminal().then_some(325),
            state,
            description: None,
            command: None,
        }
    }

    #[test]
    fn bash_kill_result_describes_the_returned_state() {
        for (state, code, result) in [
            (BgTaskStatus::Killing, "killing", None),
            (
                BgTaskStatus::FateUnknown,
                "fate_unknown",
                Some("fate_unknown"),
            ),
            (
                BgTaskStatus::TimedOut,
                "timed_out",
                Some("already_finished"),
            ),
        ] {
            let (body, detail) = build_body(task(state), 128);
            assert_eq!(body["state"], code);
            assert_eq!(
                body.get("killResult"),
                result.map(|code| json!(code)).as_ref()
            );
            assert_eq!(body["startedAtMs"], 300);
            if result.is_none() {
                assert!(body.get("exitCode").is_none());
                assert!(body.get("finishedAtMs").is_none());
            }
            assert_eq!(detail, Some(json!({})));
        }
    }

    #[test]
    fn bash_kill_bounds_command_and_moves_or_omits_invalid_description() {
        let description = format!(" {}", "x".repeat(55));
        let command = "\\".repeat(45);
        for (limit, expected) in [
            (
                256,
                json!({"command":command, "description":description, "recordMoved":["description"]}),
            ),
            (
                100,
                json!({"truncated":true, "omittedItems":1, "omittedBytes":45, "recordOmitted":["description"]}),
            ),
        ] {
            let facts = BashKillFacts {
                description: Some(description.clone()),
                command: Some(command.clone()),
                ..task(BgTaskStatus::Killed)
            };
            let (body, detail) = build_body(facts, limit);
            assert!(body.get("description").is_none());
            // The row shows the whole masked command whatever the detail keeps.
            assert_eq!(body["command"], command);
            assert_eq!(detail, Some(expected));
        }
        // A command a label can't hold whole stays out of the record.
        for long in ["x".repeat(201), "printf a\nprintf b".into()] {
            let facts = BashKillFacts {
                command: Some(long),
                ..task(BgTaskStatus::Killed)
            };
            let (body, _) = build_body(facts, 1024);
            assert!(body.get("command").is_none(), "{body}");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::builder_tests::validate;
    use crate::bash_background::persistence::{task_paths, write_task, PersistedTask};
    use crate::bash_background::shell_metadata::ShellCall;
    use crate::context::AppContext;
    use crate::protocol::{BgTaskStatus, RawRequest, Response};
    use crate::run_tool_call::{run_tool_call, ToolCallContext, ToolCallOutcome, ToolCallResult};
    use crate::subc::rich_ui::display::{self, RoutedTestSink};
    use crate::subc::{wire, BindTrust};
    use cortexkit_role_tool_display::DisplayKind;
    use serde_json::{json, Value};
    use std::{path::Path, sync::Arc};
    use subc_protocol::tool_call::ToolCallRequest;
    use subc_protocol::{Flags, Priority, PROTOCOL_VERSION};

    const TASK: &str = "bash-5294f850dad78cb2";
    const MISSING: &str = "bash-5294f850dad78cb3";
    const SESSION: &str = "display-kill-session";
    const COMMAND: &str = "printf 'kill fixture output\\n'; exit 7";
    const DESCRIPTION: &str = "Kill fixture description";

    // Both daemon reply encodings were captured before the handler collected
    // display facts. Only the fixture root and task timestamp vary between runs.
    const FINISHED_GOLDEN: &str = concat!(
        r#"{"content":[{"type":"text","text":"Task bash-5294f850dad78cb2: failed"}],"isError":false,"structuredContent":{"id":"kill-golden","success":true,"task_id":"bash-5294f850dad78cb2","status":"failed","command":"printf 'kill fixture output\\n'; exit 7","mode":"pipes","started_at":@START@,"duration_ms":25,"exit_code":7,"child_pid":null,"workdir":"@ROOT@","output_preview":"kill fixture output\n","output_truncated":false,"#,
        r#""output_path":"@ROOT@/storage/bash-tasks/13f03f51e659f3e4/bash-5294f850dad78cb2.stdout","stderr_path":"@ROOT@/storage/bash-tasks/13f03f51e659f3e4/bash-5294f850dad78cb2.stderr","live_descendants":null,"live_descendants_unavailable":"no_process_group","text":"Task bash-5294f850dad78cb2: failed"}}"#,
    );
    const MISSING_GOLDEN: &str = concat!(
        r#"{"content":[{"type":"text","text":"background task not found: bash-5294f850dad78cb3. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`."}],"isError":true,@NATIVE@"#,
        r#""structuredContent":{"id":"kill-golden","success":false,"code":"task_not_found","message":"background task not found: bash-5294f850dad78cb3. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`.","text":"background task not found: bash-5294f850dad78cb3. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`."}}"#,
    );

    fn context(root: &Path) -> AppContext {
        crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.to_owned()),
                storage_dir: Some(root.join("storage")),
                ..Default::default()
            },
        )
    }

    fn seed_finished(ctx: &AppContext, root: &Path) -> PersistedTask {
        let storage = crate::bash_background::task_storage_dir(ctx);
        let paths = task_paths(&storage, SESSION, TASK).unwrap();
        let mut metadata = PersistedTask::starting(
            TASK.into(),
            SESSION.into(),
            COMMAND.into(),
            root.to_owned(),
            Some(root.to_owned()),
            None,
            false,
            false,
        );
        metadata.mark_terminal(BgTaskStatus::Failed, Some(7), None);
        metadata.duration_ms = Some(25);
        metadata.started_at = metadata.finished_at.unwrap() - 25;
        metadata.completion_has_env_secrets = Some(false);
        metadata.completion_has_non_ticket_env_secrets = Some(false);
        metadata.completion_has_secret_placeholders = Some(false);
        metadata.shell_call = Some(ShellCall {
            description: Some(DESCRIPTION.into()),
            session: SESSION.into(),
            call_id: None,
            kind: "shell".into(),
        });
        write_task(&paths.json, &metadata).unwrap();
        std::fs::write(&paths.stdout, "kill fixture output\n").unwrap();
        std::fs::write(&paths.stderr, "").unwrap();
        metadata
    }

    fn kill(req: RawRequest, ctx: &AppContext) -> Response {
        crate::commands::bash_kill::handle(&req, ctx)
    }

    fn invoke(ctx: &AppContext, root: &Path, task: &str, session: &str) -> ToolCallResult {
        let args = json!({"taskId":task});
        let format = crate::subc_format::FormatContext::from_tool_call("bash_kill", &args, root);
        let call = ToolCallContext {
            project_root: root.to_owned(),
            session_id: Some(session.into()),
            request_id: "kill-golden".into(),
            diagnostics_on_edit: false,
            preview: false,
            edit_slot_survives: None,
            report_registration_downgrade: false,
            standard_edit_grammar: true,
            head_catalog_key: None,
            disabled_tools: Some(Arc::new(Vec::new())),
            worker_session: false,
            host_tool_names: None,
        };
        let finalizer = |response: &mut Response, text: &mut String| {
            crate::response_finalize::finalize_tool_response(
                response,
                text,
                ctx,
                session,
                "bash_kill",
                false,
            );
        };
        let ToolCallOutcome::Unary(result) = run_tool_call(
            "bash_kill",
            args,
            &format,
            &call,
            ctx,
            &kill,
            Some(&finalizer),
            None,
        );
        result
    }

    fn wire_body(result: &ToolCallResult, tool_result_body: bool) -> String {
        let mut frame = wire::build_tool_response_frame(
            PROTOCOL_VERSION,
            crate::subc::route_key(1, 1),
            1,
            Flags::new(false, Priority::Interactive, false),
            result,
            wire::ToolResponsePolicy {
                tool_result_body,
                ..BindTrust::FirstParty.into()
            },
        )
        .unwrap();
        frame.project_tool_result().unwrap();
        String::from_utf8(frame.frame.body).unwrap()
    }

    #[test]
    fn bash_kill_record_reply_golden() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let ctx = context(root.path());
        let metadata = seed_finished(&ctx, project);
        for task in [MISSING, TASK] {
            let (result, record, detail) = registered_kill(&ctx, project, task, SESSION, task);
            assert_eq!(
                result.response.success,
                task == TASK,
                "{:?}",
                result.response.data
            );
            for native in [false, true] {
                let expected = if task == TASK {
                    FINISHED_GOLDEN
                        .replace("@ROOT@", project.to_str().unwrap())
                        .replace("@START@", &metadata.started_at.to_string())
                } else {
                    MISSING_GOLDEN.replace(
                        "@NATIVE@",
                        if native {
                            r#""errorCode":"task_not_found","#
                        } else {
                            ""
                        },
                    )
                };
                assert_eq!(
                    wire_body(&result, native),
                    expected,
                    "task={task}, native={native}"
                );
            }
            if task == TASK {
                assert_eq!(record["killResult"], "already_finished");
                assert_eq!(record["state"], "failed");
                assert_eq!(record["exitCode"], 7);
                assert_eq!(record["startedAtMs"], metadata.started_at);
                assert_eq!(record["finishedAtMs"], metadata.finished_at.unwrap());
                assert_eq!(record["description"], DESCRIPTION);
                assert_eq!(record["command"], COMMAND);
                assert_eq!(detail, Some(json!({"command":COMMAND})));
            } else {
                assert_eq!(record["outcome"], "error");
                assert_eq!(record["reason"], "task_not_found");
                assert_eq!(detail, None);
            }
            assert_eq!(record["taskId"], task);
            let path = project.to_str().unwrap();
            assert!(!record.to_string().contains(path));
            if let Some(detail) = detail {
                assert!(!detail.to_string().contains(path));
            }
        }
        ctx.bash_background().shutdown();
    }

    fn registered_kill(
        ctx: &AppContext,
        root: &Path,
        task: &str,
        session: &str,
        key: &str,
    ) -> (ToolCallResult, Value, Option<Value>) {
        let root_id = crate::subc::ProjectRootId::from_path(root).unwrap();
        let mut route = crate::subc::test_support::route_identity(&root_id, session);
        let data = Arc::get_mut(&mut route.0).unwrap();
        data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
        let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut data.spawn_principal
        else {
            panic!("expected a bound route");
        };
        *principal_id = Some("reserved:broca".into());
        let mut call = ToolCallRequest::new("bash_kill", json!({"taskId":task}));
        call.call_key = Some(key.into());
        call.schema_pin = Some(display::test_record_pin("bash_kill"));
        let ledger_key = crate::subc::tool_provider::LedgerEdge::key(&route, key);
        let limit = 128;
        let mut sink = display::with_detail_byte_limit_for_test(limit, || {
            display::with_test_resolver(|| RoutedTestSink::capture(&ledger_key, &route, &call))
        });
        let result = {
            let _guard = display::enter(Some(&ledger_key));
            let result = invoke(ctx, root, task, session);
            display::handler_ready(Some(&ledger_key), &result.response);
            result
        };
        let code = result.response.data["code"].as_str();
        display::reply(&ledger_key, false, !result.response.success, code);
        let (kind, record) = sink.try_next_write().expect("kill record published");
        assert_eq!(kind, DisplayKind::Record);
        validate(DisplayKind::Record, &record);
        let detail = result.response.success.then(|| {
            let (kind, body) = sink
                .try_next_write()
                .expect("successful kill detail published");
            assert_eq!(kind, DisplayKind::Detail);
            validate(DisplayKind::Detail, &body);
            assert_eq!(
                super::super::cut_detail(body.clone(), limit as usize).as_ref(),
                Some(&body)
            );
            body
        });
        sink.assert_empty();
        (result, record, detail)
    }

    #[test]
    fn bash_kill_registered_repeat_reports_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ctx = context(root);
        let registry = ctx.bash_background();
        let task = registry
            .spawn(
                crate::sandbox_spawn::SpawnPlan::Unsandboxed,
                "exec sleep 30",
                SESSION.into(),
                root.to_owned(),
                Default::default(),
                crate::bash_background::HardKill::Default,
                None,
                crate::bash_background::task_storage_dir(&ctx),
                1,
                false,
                false,
                Some(root.to_owned()),
            )
            .unwrap();
        for key in ["kill-first", "kill-repeat"] {
            let (reply, record, _) = registered_kill(&ctx, root, &task, SESSION, key);
            assert!(reply.response.success, "{:?}", reply.response.data);
            assert_eq!(record["outcome"], "success");
            assert_eq!(record["state"], "killed");
            assert_eq!(record["killResult"], "stopped");
            assert_eq!(record["taskId"], task);
            assert!(record.get("description").is_none());
        }
        registry.shutdown();
    }

    #[test]
    fn bash_kill_cross_session_fallback_keeps_only_non_text_facts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ctx = context(root);
        seed_finished(&ctx, root);
        let (result, body, detail) = registered_kill(
            &ctx,
            root,
            TASK,
            "display-kill-other-session",
            "kill-relaxed",
        );
        assert!(result.response.success, "{:?}", result.response.data);
        assert_eq!(body["killResult"], "already_finished");
        assert!(body.get("description").is_none());
        assert_eq!(detail, Some(json!({})));
        ctx.bash_background().shutdown();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_kill_registered_scope_error_has_error_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ctx = context(root);
        let metadata = seed_finished(&ctx, root);
        let (reply, _, _) = registered_kill(&ctx, root, TASK, SESSION, "kill-adopt");
        assert!(reply.response.success, "{:?}", reply.response.data);
        let paths = task_paths(
            &crate::bash_background::task_storage_dir(&ctx),
            SESSION,
            TASK,
        )
        .unwrap();
        // Keep the task loaded but make its persisted scope information unreadable.
        std::fs::write(&paths.json, "not task metadata").unwrap();
        let (reply, record, _) = registered_kill(&ctx, root, TASK, SESSION, "kill-failed");
        write_task(&paths.json, &metadata).unwrap();
        assert!(!reply.response.success);
        assert_eq!(reply.response.data["code"], "kill_failed");
        assert_eq!(record["outcome"], "error");
        assert_eq!(record["reason"], "kill_failed");
        assert_eq!(record["taskId"], TASK);
        assert!(record.get("state").is_none());
        assert!(record.get("killResult").is_none());
        ctx.bash_background().shutdown();
    }
}
