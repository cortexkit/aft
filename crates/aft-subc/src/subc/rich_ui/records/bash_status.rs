use super::{fields, registry::Build};
use aft_tools::capture::Facts;
use cortexkit_role_tool_display::{canonical_body, FieldKind, RecordSchema};
use serde_json::{json, Map, Value};

pub(super) fn schema() -> RecordSchema {
    use FieldKind::*;
    RecordSchema::new(
        "aft/bash-status/1",
        1,
        [
            ("taskId", Id),
            ("description", Label),
            ("command", Label),
            ("state", Code),
            ("exitCode", Integer),
            ("startedAtMs", Timestamp),
            ("finishedAtMs", Timestamp),
            ("outputArtifact", Code),
            ("outputStart", Integer),
            ("outputEnd", Integer),
            ("stderrStart", Integer),
            ("stderrEnd", Integer),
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
    let Some(Facts::BashStatus(facts)) = input.facts else {
        return None;
    };
    let record = input.body.as_object_mut().unwrap();
    let id = json!(facts.task_id);
    if FieldKind::Id.validate_scalar(&id) {
        record.insert("taskId".into(), id);
    }
    record.insert("state".into(), json!(facts.state));
    if let Some(description) = facts.description {
        record.insert("description".into(), json!(description));
    }
    fields::insert_command(record, facts.record_command);
    if let Some(exit_code) = facts.exit_code {
        record.insert("exitCode".into(), json!(exit_code));
    }
    let artifact = match facts.mode {
        crate::bash_background::persistence::BgMode::Pty => "pty",
        crate::bash_background::persistence::BgMode::Pipes => "stdout",
    };
    if facts.output.is_some() {
        record.insert("outputArtifact".into(), json!(artifact));
    }
    for (name, value) in [
        ("startedAtMs", Some(facts.started_at)),
        ("finishedAtMs", facts.finished_at),
        ("outputStart", facts.output.as_ref().map(|page| page.start)),
        ("outputEnd", facts.output.as_ref().map(|page| page.end)),
        ("stderrStart", facts.stderr.as_ref().map(|page| page.start)),
        ("stderrEnd", facts.stderr.as_ref().map(|page| page.end)),
    ] {
        if let Some(value) = value.and_then(|value| i64::try_from(value).ok()) {
            record.insert(name.into(), json!(value));
        }
    }

    let candidates = [
        ("command", facts.command),
        (artifact, facts.output.and_then(|page| page.text)),
        ("stderr", facts.stderr.and_then(|page| page.text)),
    ];
    let pieces: Vec<_> = candidates
        .iter()
        .filter_map(|(key, text)| {
            let text = text.as_ref()?;
            let cost = key.len() + 6 + text.text.chars().map(escaped_bytes).sum::<usize>();
            Some((*key, text, cost))
        })
        .collect();
    let leaving = fields::fit_record(record);
    let limit = input.detail_limit;
    let mut detail = fields::move_record_fields(Map::new(), leaving.clone(), limit)?;
    let whole_bytes = size(&detail) + pieces.iter().map(|(_, _, cost)| *cost).sum::<usize>()
        - usize::from(detail.is_empty() && !pieces.is_empty());
    if whole_bytes <= limit && pieces.iter().all(|(_, text, _)| text.omitted_bytes == 0) {
        for (key, text, _) in pieces {
            detail.insert(key.into(), json!(text.text));
        }
        return Some(Value::Object(detail));
    }

    // Reserve the cut marker before filling the body with masked text prefixes.
    detail = fields::move_record_fields(super::object(json!({"truncated": true})), leaving, limit)?;
    let mut remaining = limit - size(&detail);
    for (key, text, _) in pieces {
        let overhead = key.len() + 6;
        if remaining < overhead {
            continue;
        }
        let mut budget = remaining - overhead;
        let mut end = 0;
        for character in text.text.chars() {
            let cost = escaped_bytes(character);
            if budget < cost {
                break;
            }
            budget -= cost;
            end += character.len_utf8();
        }
        if end != 0 || text.text.is_empty() {
            detail.insert(key.into(), json!(&text.text[..end]));
            remaining = budget;
        }
    }
    Some(Value::Object(detail))
}

fn size(detail: &Map<String, Value>) -> usize {
    canonical_body(detail).unwrap().len()
}

fn escaped_bytes(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        '\u{0}'..='\u{1f}' => 6,
        _ => character.len_utf8(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::{
        persistence::{
            create_task_layout, read_task_at, write_task_at, BgMode, PersistedTask, ResolvedTask,
        },
        shell_metadata::ShellCall,
        BgTaskStatus,
    };
    use crate::context::AppContext;
    use crate::protocol::{RawRequest, Response};
    use cortexkit_role_tool_display::{
        schema::{validate_detail, validate_record},
        validate_write, DisplayKind, DisplayWrite,
    };
    use std::{fs, path::PathBuf};

    const SESSION: &str = "status-session";
    const TASK: &str = "bash-00000000000000a1";
    const MISSING: &str = "bash-00000000000000a2";
    const STARTED: u64 = 1_700_000_000_000;
    const FINISHED: u64 = STARTED + 1350;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        ctx: AppContext,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap().join("project");
            fs::create_dir(&root).unwrap();
            let ctx = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config {
                    project_root: Some(root.clone()),
                    storage_dir: Some(root.join("storage")),
                    harness: Some(crate::harness::Harness::Runner),
                    ..Default::default()
                },
            );
            ctx.bash_background()
                .set_harness(crate::harness::Harness::Runner);
            Self {
                _dir: dir,
                root,
                ctx,
            }
        }

        fn seed(&self, mode: BgMode, running: bool) -> ResolvedTask {
            self.seed_for(SESSION, mode, running)
        }

        fn seed_for(&self, session: &str, mode: BgMode, running: bool) -> ResolvedTask {
            let storage = crate::bash_background::task_storage_dir(&self.ctx);
            let layout = create_task_layout(&storage, session, TASK).unwrap();
            let mut task = PersistedTask::starting(
                TASK.into(),
                session.into(),
                "printf sample".into(),
                self.root.clone(),
                Some(self.root.clone()),
                None,
                true,
                false,
            );
            task.harness = Some(crate::harness::Harness::Runner.storage_segment());
            task.started_at = STARTED;
            task.mode = mode;
            if running {
                task.status = BgTaskStatus::Running;
            } else {
                task.mark_terminal(BgTaskStatus::Failed, Some(13), None);
                task.finished_at = Some(FINISHED);
                task.duration_ms = Some(1350);
            }
            task.completion_has_env_secrets = Some(false);
            task.completion_has_non_ticket_env_secrets = Some(false);
            write_task_at(&layout, &task).unwrap();
            fs::write(&layout.paths.stdout, b"stdout sample\n").unwrap();
            fs::write(&layout.paths.stderr, b"stderr sample!\n").unwrap();
            fs::write(&layout.paths.pty, b"pty sample\r\n").unwrap();
            layout
        }

        fn change(&self, layout: &ResolvedTask, f: impl FnOnce(&mut PersistedTask)) {
            let mut task = read_task_at(layout).unwrap();
            f(&mut task);
            write_task_at(layout, &task).unwrap();
        }

        fn replay(&self, session: &str) {
            self.ctx
                .bash_background()
                .replay_session(
                    &crate::bash_background::task_storage_dir(&self.ctx),
                    session,
                )
                .unwrap();
        }

        fn status(&self, args: Value, session: &str, observation_only: bool) -> Response {
            let request: RawRequest = serde_json::from_value(json!({
                "id":"status-reply", "command":"bash_status", "session_id":session, "params":args,
            }))
            .unwrap();
            crate::commands::bash_status::handle_with_observation_only(
                &request,
                &self.ctx,
                observation_only,
            )
        }

        fn encoded(response: Response, negotiated: bool) -> String {
            use crate::subc::{
                manifest::control_flags,
                route_state::route_key,
                wire::{build_tool_response_frame, ToolResponsePolicy},
                ToolCallResult,
            };
            let mut policy = ToolResponsePolicy::for_retention();
            policy.tool_result_body = negotiated;
            let text = aft_tools::subc_format::format_response("bash_status", &response, false);
            let mut frame = build_tool_response_frame(
                subc_protocol::PROTOCOL_VERSION,
                route_key(41, 1),
                7,
                control_flags(),
                &ToolCallResult { text, response },
                policy,
            )
            .unwrap();
            frame.project_tool_result().unwrap();
            String::from_utf8(frame.body.clone()).unwrap()
        }

        fn capture(
            &self,
            args: Value,
            session: &str,
            limit: u64,
        ) -> (Response, Value, Option<Value>) {
            self.capture_with_observation_only(args, session, limit, true)
        }

        fn capture_with_observation_only(
            &self,
            args: Value,
            session: &str,
            limit: u64,
            observation_only: bool,
        ) -> (Response, Value, Option<Value>) {
            use super::super::super::{display, outbox};
            display::with_detail_byte_limit_for_test(limit, || {
                let slot = aft_tools::capture::Slot::new(display::detail_byte_limit() as usize);
                let response = {
                    let _guard = aft_tools::capture::enter(Some(slot.clone()));
                    self.status(args.clone(), session, observation_only)
                };
                let facts = slot.take();
                assert_eq!(facts.is_some(), response.success, "{response:?}");
                let mut record = json!({"outcome":if response.success {"success"} else {"error"}, "durationMs":2});
                if !response.success {
                    record["reason"] = response.data["code"].clone();
                }
                let detail = build(Build {
                    body: &mut record,
                    arguments: &args,
                    root: &self.root,
                    facts,
                    detail_limit: slot.detail_limit(),
                    error: !response.success,
                    consent_denied: false,
                });
                let check_write = |kind, value: &Value| {
                    let body = value.as_object().unwrap();
                    let bytes = validate_write(
                        &DisplayWrite::new(
                            subc_protocol::Principal::Direct,
                            "status-example",
                            kind,
                            &display::test_record_pin("bash_status"),
                            body.clone(),
                        ),
                        &outbox::ceilings(),
                    )
                    .unwrap();
                    assert!(!String::from_utf8(bytes)
                        .unwrap()
                        .contains(self.root.to_str().unwrap()));
                };
                validate_record(record.as_object().unwrap(), &schema()).unwrap();
                check_write(DisplayKind::Record, &record);
                if let Some(detail) = &detail {
                    validate_detail(detail.as_object().unwrap()).unwrap();
                    check_write(DisplayKind::Detail, detail);
                    assert_eq!(
                        super::super::cut_detail(detail.clone(), slot.detail_limit()),
                        Some(detail.clone())
                    );
                } else {
                    assert!(!response.success, "detail was dropped");
                }
                (response, record, detail)
            })
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.ctx.bash_background().detach();
        }
    }

    fn description(value: &str) -> ShellCall {
        ShellCall {
            description: Some(value.into()),
            session: SESSION.into(),
            call_id: None,
            kind: "bash".into(),
        }
    }

    const LIMIT: u64 = 3 * 1024 * 1024;

    #[test]
    fn bash_status_reply_golden() {
        // Captured with the same fixture and wire encoder before status capture was added.
        const SUCCESS_HEAD: &str = concat!(
            r#"{"content":[{"type":"text","text":"Task bash-00000000000000a1: failed (exit 13)\noutput page (next outputOffset: 14, has_more: false):\ntdout sample\n\nstderr page (next stderrOffset: 15, has_more: false):\nderr sample!\n"}],"isError":false,"#,
            r#""structuredContent":{"id":"status-reply","success":true,"task_id":"bash-00000000000000a1","status":"failed","command":"printf sample","mode":"pipes","started_at":1700000000000,"duration_ms":1350,"exit_code":13,"child_pid":null,"workdir":"${PROJECT}","#,
            r#""output_preview":"stdout sample\n\nstderr sample!\n","output_truncated":false,"output_path":"${STDOUT}","stderr_path":"${STDERR}","live_descendants":null,"live_descendants_unavailable":"not_checked","#,
        );
        const SUCCESS_TAIL: &str = concat!(
            r#""output_page_text":"tdout sample\n","output_chunk_base64":"dGRvdXQgc2FtcGxlCg==","output_next_offset":14,"output_has_more":false,"stderr_page_text":"derr sample!\n","stderr_chunk_base64":"ZGVyciBzYW1wbGUhCg==","stderr_next_offset":15,"stderr_has_more":false,"#,
            r#""text":"Task bash-00000000000000a1: failed (exit 13)\noutput page (next outputOffset: 14, has_more: false):\ntdout sample\n\nstderr page (next stderrOffset: 15, has_more: false):\nderr sample!\n"}}"#,
        );
        const LEGACY_ERROR: &str = r#"{"content":[{"type":"text","text":"The viewed task was not found."}],"isError":true,"structuredContent":{"id":"status-reply","success":false,"code":"task_not_found","message":"The viewed task was not found.","text":"The viewed task was not found."}}"#;
        const NEGOTIATED_ERROR: &str = r#"{"content":[{"type":"text","text":"The viewed task was not found."}],"isError":true,"errorCode":"task_not_found","structuredContent":{"id":"status-reply","success":false,"code":"task_not_found","message":"The viewed task was not found.","text":"The viewed task was not found."}}"#;
        // Windows reports why a pipes task has no descendant listing.
        let platform_field = if cfg!(windows) {
            r#""live_descendants_summary":"live descendant check n/a on Windows (background tasks do not use a Job Object)","#
        } else {
            ""
        };
        let success = format!("{SUCCESS_HEAD}{platform_field}{SUCCESS_TAIL}");
        let fixture = Fixture::new();
        let layout = fixture.seed(BgMode::Pipes, false);
        fixture.change(&layout, |task| {
            task.shell_call = Some(description("Hidden launch label"))
        });
        fixture.replay(SESSION);
        for negotiated in [false, true] {
            for (arguments, expected) in [
                (
                    json!({"task_id": TASK, "output_offset": 1, "stderr_offset": 2}),
                    success.as_str(),
                ),
                (
                    json!({"task_id": MISSING}),
                    if negotiated {
                        NEGOTIATED_ERROR
                    } else {
                        LEGACY_ERROR
                    },
                ),
            ] {
                let baseline = {
                    let _guard = aft_tools::capture::enter(None);
                    fixture.status(arguments.clone(), SESSION, true)
                };
                let (response, _, _) = fixture.capture(arguments.clone(), SESSION, LIMIT);
                let mut wire = Fixture::encoded(response, negotiated);
                assert_eq!(
                    wire,
                    Fixture::encoded(baseline, negotiated),
                    "capture changed the reply: {arguments}; negotiated={negotiated}"
                );
                let quote = |value: &str| serde_json::to_string(value).unwrap();
                for (path, token) in [
                    (&layout.paths.stdout, "${STDOUT}"),
                    (&layout.paths.stderr, "${STDERR}"),
                    (&fixture.root, "${PROJECT}"),
                ] {
                    wire = wire.replace(&quote(path.to_str().unwrap()), &quote(token));
                }
                assert_eq!(wire, expected, "{arguments}; negotiated={negotiated}");
            }
        }
    }

    #[test]
    fn bash_status_records_task_times_and_no_unrequested_output() {
        let fixture = Fixture::new();
        fixture.seed(BgMode::Pipes, true);
        let (_, record, detail) = fixture.capture(json!({"task_id":TASK}), SESSION, LIMIT);
        assert_eq!(
            record,
            json!({"outcome":"success", "durationMs":2, "taskId":TASK, "state":"running", "startedAtMs":STARTED,
            "command":"printf sample"})
        );
        assert_eq!(detail.unwrap(), json!({"command":"printf sample"}));

        let fixture = Fixture::new();
        let layout = fixture.seed(BgMode::Pipes, false);
        fixture.change(&layout, |task| {
            task.shell_call = Some(description("Compile fixture"));
            // The finish time must not be reconstructed from the rounded runtime.
            task.duration_ms = Some(42);
        });
        let (_, record, detail) = fixture.capture(json!({"task_id":TASK}), SESSION, LIMIT);
        assert_eq!(
            record,
            json!({"outcome":"success", "durationMs":2, "taskId":TASK, "state":"failed",
            "exitCode":13, "startedAtMs":STARTED, "finishedAtMs":FINISHED, "description":"Compile fixture",
            "command":"printf sample"})
        );
        assert_eq!(detail.unwrap(), json!({"command":"printf sample"}));
    }

    #[test]
    fn bash_status_cross_session_fallback_omits_command_and_description() {
        let fixture = Fixture::new();
        let layout = fixture.seed(BgMode::Pipes, false);
        fixture.change(&layout, |task| {
            task.shell_call = Some(description("Compile fixture"));
        });
        let arguments = json!({"task_id":TASK});
        let (response, mut own_record, own_detail) =
            fixture.capture_with_observation_only(arguments.clone(), SESSION, LIMIT, false);
        assert!(response.success, "{response:?}");
        assert_eq!(own_record["description"], "Compile fixture");
        assert_eq!(own_detail, Some(json!({"command":"printf sample"})));

        let other_session = "not-the-owner";
        let baseline = {
            let _guard = aft_tools::capture::enter(None);
            fixture.status(arguments.clone(), other_session, false)
        };
        let (response, record, detail) =
            fixture.capture_with_observation_only(arguments, other_session, LIMIT, false);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["command"], "printf sample");
        assert_eq!(
            Fixture::encoded(response, true),
            Fixture::encoded(baseline, true)
        );
        // Another session's task keeps neither its description nor its command.
        own_record.as_object_mut().unwrap().remove("description");
        own_record.as_object_mut().unwrap().remove("command");
        assert_eq!((record, detail), (own_record, Some(json!({}))));
    }

    #[test]
    fn bash_status_records_independent_pipe_windows_and_chains_each_cursor() {
        let fixture = Fixture::new();
        let layout = fixture.seed(BgMode::Pipes, false);
        let stdout = "stdout-0123456789\n".repeat(4100);
        let stderr = "stderr-abcdefghijklmnopqrstuvwxyz\n".repeat(2600);
        fs::write(layout.paths.stdout, &stdout).unwrap();
        fs::write(layout.paths.stderr, &stderr).unwrap();
        fixture.replay(SESSION);

        let mut out = 3;
        let mut err = 5;
        while out < stdout.len() || err < stderr.len() {
            let (reply, record, detail) = fixture.capture(
                json!({"task_id":TASK, "output_mode":"screen",
                "output_offset":out, "stderr_offset":err}),
                SESSION,
                LIMIT,
            );
            assert_eq!(record["outputArtifact"], "stdout");
            assert_eq!(record["outputStart"], out);
            assert_eq!(record["outputEnd"], reply.data["output_next_offset"]);
            assert_eq!(record["stderrStart"], err);
            assert_eq!(record["stderrEnd"], reply.data["stderr_next_offset"]);
            let detail = detail.unwrap();
            let next_out = reply.data["output_next_offset"].as_u64().unwrap() as usize;
            let next_err = reply.data["stderr_next_offset"].as_u64().unwrap() as usize;
            assert!(next_out <= stdout.len() && (next_out > out || next_out == stdout.len()));
            assert!(next_err <= stderr.len() && (next_err > err || next_err == stderr.len()));
            if (out, err) == (3, 5) {
                assert!(next_out < stdout.len() && next_err < stderr.len());
            }
            assert_eq!(reply.data["output_has_more"], next_out < stdout.len());
            assert_eq!(reply.data["stderr_has_more"], next_err < stderr.len());
            assert_eq!(detail["stdout"], &stdout[out..next_out]);
            assert_eq!(detail["stderr"], &stderr[err..next_err]);
            (out, err) = (next_out, next_err);
        }

        let (reply, record, detail) = fixture.capture(
            json!({"task_id":TASK, "output_mode":"raw", "stderr_offset":3}),
            SESSION,
            LIMIT,
        );
        assert!(record.get("outputArtifact").is_none());
        assert!(record.get("outputStart").is_none() && record.get("outputEnd").is_none());
        assert_eq!(record["stderrStart"], 3);
        assert_eq!(record["stderrEnd"], reply.data["stderr_next_offset"]);
        let next_err = reply.data["stderr_next_offset"].as_u64().unwrap() as usize;
        assert!(next_err > 3 && next_err < stderr.len());
        let detail = detail.unwrap();
        assert!(detail.get("stdout").is_none());
        assert_eq!(detail["stderr"], &stderr[3..next_err]);

        let (_, record, _) = fixture.capture(
            json!({"task_id":TASK, "output_offset":u64::MAX}),
            SESSION,
            LIMIT,
        );
        assert_eq!(record["outputStart"], stdout.len());
        assert_eq!(record["outputEnd"], stdout.len());
    }

    #[test]
    fn bash_status_records_only_masked_pty_text_and_masks_the_command_and_label() {
        use crate::log_redact::SECRET_PLACEHOLDER;
        let fixture = Fixture::new();
        let layout = fixture.seed(BgMode::Pty, false);
        fixture.change(&layout, |task| {
            task.command = "curl --user demo:command-only-secret https://example.invalid".into();
            task.shell_call = Some(description("Test --token description-only-secret"));
        });
        let output = "prefix\n{\"password\":\"page-only-secret-value\"}\n";
        fs::write(layout.paths.pty, output).unwrap();
        fixture.replay(SESSION);
        let (reply, record, detail) = fixture.capture(
            json!({"task_id":TASK, "output_mode":"raw",
            "output_offset":7, "stderr_offset":3}),
            SESSION,
            LIMIT,
        );
        let detail = detail.unwrap();
        for secret in [
            "command-only-secret",
            "description-only-secret",
            "page-only-secret-value",
        ] {
            assert!(!record.to_string().contains(secret));
            assert!(!detail.to_string().contains(secret));
        }
        assert!(record["description"]
            .as_str()
            .unwrap()
            .contains(SECRET_PLACEHOLDER));
        assert!(detail["command"]
            .as_str()
            .unwrap()
            .contains(SECRET_PLACEHOLDER));
        assert_eq!(
            detail["pty"],
            format!("{{\"password\":\"{SECRET_PLACEHOLDER}\"}}\n")
        );
        assert_eq!(detail["pty"], reply.data["output_page_text"]);
        assert_eq!(record["outputArtifact"], "pty");
        assert_eq!(record["outputStart"], 7);
        assert_eq!(record["outputEnd"], output.len());
        assert!(record.get("stderrStart").is_none());
        assert!(reply.data["pty_raw"]
            .as_str()
            .unwrap()
            .contains("page-only-secret-value"));
        assert!(detail.get("pty_raw").is_none());
        assert!(detail.get("output_chunk_base64").is_none());
        assert!(!detail
            .to_string()
            .contains(reply.data["output_chunk_base64"].as_str().unwrap()));
    }

    #[test]
    fn bash_status_detail_limits_mark_cuts_without_losing_the_window() {
        let fixture = Fixture::new();
        let layout = fixture.seed(BgMode::Pipes, false);
        fixture.change(&layout, |task| {
            task.shell_call = Some(description(" using a deliberately invalid label"))
        });
        let output = "é\"\n".repeat(500);
        fs::write(layout.paths.stdout, &output).unwrap();
        fixture.replay(SESSION);
        let (_, record, detail) =
            fixture.capture(json!({"task_id":TASK, "output_offset":0}), SESSION, 145);
        assert!(record.get("description").is_none());
        assert_eq!(record["outputEnd"], output.len());
        let detail = detail.unwrap();
        assert_eq!(detail["description"], " using a deliberately invalid label");
        assert_eq!(detail["recordMoved"], json!(["description"]));
        assert_eq!(detail["truncated"], true);
        assert_eq!(detail["command"], "printf sample");
        let shown = detail["stdout"].as_str().unwrap();
        assert!(!shown.is_empty() && shown.len() < output.len() && output.starts_with(shown));
    }

    #[test]
    fn bash_status_missing_foreign_and_erased_observations_have_no_task_facts() {
        use crate::bash_background::watches::WatchPattern;
        use aft_engine::test_bridge::bash_remote::registry_support::register_unpersisted_watch;
        let fixture = Fixture::new();
        let db = std::sync::Arc::new(std::sync::Mutex::new(
            crate::db::open(&fixture.root.join("aft.db")).unwrap(),
        ));
        fixture.ctx.set_db(db.clone());
        let registry = fixture.ctx.bash_background();
        registry.set_db_pool(db.clone());
        let layout = fixture.seed(BgMode::Pipes, false);
        fixture.change(&layout, |task| {
            task.shell_call = Some(description("Not visible to the observer"))
        });
        fixture.replay(SESSION);
        let missing = |id, session| {
            let (response, record, detail) =
                fixture.capture(json!({"task_id":id, "output_offset":0}), session, LIMIT);
            assert_eq!(response.data["code"], "task_not_found");
            assert_eq!(
                record,
                json!({"outcome":"error", "reason":"task_not_found", "durationMs":2})
            );
            assert!(detail.is_none());
        };
        missing(MISSING, SESSION);
        missing(TASK, "not-the-owner");

        register_unpersisted_watch(
            registry,
            TASK.into(),
            WatchPattern::Substring("never matches".into()),
            false,
        );
        crate::db::bash_tasks::delete_bash_task(
            &db.lock().unwrap(),
            &crate::harness::Harness::Runner.storage_segment(),
            SESSION,
            TASK,
        )
        .unwrap();
        assert!(registry.has_erased_watch_reference(TASK));
        assert!(
            layout.paths.stdout.is_file(),
            "the erased row must not hide a missing file"
        );
        missing(TASK, SESSION);
    }

    #[test]
    fn bash_status_page_withholds_text_when_masking_or_artifact_ownership_is_unproven() {
        let fixture = Fixture::new();
        let layout = fixture.seed(BgMode::Pipes, false);
        fixture.change(&layout, |task| {
            task.completion_has_env_secrets = None;
            task.shell_call = Some(description("Unproven description"));
        });
        fixture.replay(SESSION);
        let (_, record, detail) =
            fixture.capture(json!({"task_id":TASK, "output_offset":0}), SESSION, LIMIT);
        assert_eq!(record["outputEnd"], 14);
        assert!(record.get("description").is_none());
        assert_eq!(detail.unwrap(), json!({}));

        let fixture = Fixture::new();
        let own = fixture.seed(BgMode::Pipes, false);
        let foreign = fixture.seed_for("other-owner", BgMode::Pipes, false);
        fs::write(&foreign.paths.stdout, "unrelated data\n").unwrap();
        fs::write(&own.paths.stdout, "authorized one\n").unwrap();
        fixture.replay("other-owner");
        let (_, record, detail) =
            fixture.capture(json!({"task_id":TASK, "output_offset":0}), SESSION, LIMIT);
        assert_eq!(record["outputEnd"], 15);
        assert_eq!(detail.unwrap(), json!({"command":"printf sample"}));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_status_publishes_the_registered_record() {
        use super::super::super::display;
        use crate::subc::{test_support, tool_provider, ProjectRootId};
        use std::sync::Arc;
        use subc_protocol::tool_call::ToolCallRequest;

        let fixture = Fixture::new();
        fixture.seed(BgMode::Pipes, false);
        let root = ProjectRootId::from_path(&fixture.root).unwrap();
        let mut route = test_support::route_identity(&root, SESSION);
        let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut Arc::get_mut(&mut route.0).unwrap().spawn_principal
        else {
            panic!("expected a route-bound requester");
        };
        *principal_id = Some("reserved:broca".into());
        let args = json!({"task_id":TASK});
        let mut call = ToolCallRequest::new("bash_status", args.clone());
        call.call_key = Some("record-bash-status".into());
        call.schema_pin = Some(display::test_record_pin("bash_status"));
        let key = tool_provider::LedgerEdge::key(&route, "record-bash-status");
        let mut sink =
            display::with_test_resolver(|| display::RoutedTestSink::capture(&key, &route, &call));
        {
            let _guard = display::enter(Some(&key));
            let response = fixture.status(args, SESSION, true);
            assert!(response.success, "{response:?}");
            display::handler_ready(Some(&key), &response);
            display::reply(&key, false, false, None);
        }
        let record = sink.next_summary(DisplayKind::Record).await;
        assert_eq!(record["taskId"], TASK);
        assert_eq!(record["finishedAtMs"], FINISHED);
        assert_eq!(record["outcome"], "success");
    }
}
