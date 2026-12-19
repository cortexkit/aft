use crate::bash_background::{persistence::BgMode, BgTaskStatus};
use serde_json::{json, Value};

// The tool-display text_lines field caps both the array and its line text.
const MAX_LINES: usize = 3;
const MAX_CHARS: usize = 200;

pub(crate) fn from_streams(
    metadata: &crate::bash_background::persistence::PersistedTask,
    stdout: &str,
    stderr: &str,
    remask: impl Fn(&str) -> Option<String>,
) -> Option<Value> {
    let stdout = clean_stream(stdout, &remask)?;
    let stderr = if metadata.mode == BgMode::Pty {
        // PTYs capture one combined stream; it is already in stdout.
        std::borrow::Cow::Borrowed("")
    } else {
        clean_stream(stderr, &remask)?
    };
    let mut tail: Vec<_> = stderr
        .lines()
        .rev()
        .map(|line| (line, true))
        .chain(stdout.lines().rev().map(|line| (line, false)))
        .filter(|(line, _)| !line.is_empty())
        .take(MAX_LINES)
        .enumerate()
        .map(|(index, (line, stderr))| {
            let end = line
                .char_indices()
                .nth(MAX_CHARS)
                .map_or(line.len(), |(i, _)| i);
            let mut item = json!({"text": &line[..end]});
            if index == 0
                && (metadata.exit_code.is_some_and(|code| code != 0)
                    || matches!(
                        metadata.status,
                        BgTaskStatus::Killed | BgTaskStatus::TimedOut
                    ))
            {
                item["tone"] = json!("danger");
            } else if stderr {
                item["tone"] = json!("muted");
            }
            item
        })
        .collect();
    tail.reverse();
    (!tail.is_empty()).then_some(Value::Array(tail))
}

fn clean_stream<'a>(
    stream: &'a str,
    remask: &impl Fn(&str) -> Option<String>,
) -> Option<std::borrow::Cow<'a, str>> {
    if !stream.chars().any(|ch| ch != '\n' && ch.is_control()) {
        return Some(std::borrow::Cow::Borrowed(stream));
    }

    #[derive(Default)]
    struct PlainText(String);
    impl vte::Perform for PlainText {
        fn print(&mut self, ch: char) {
            if !ch.is_control() {
                self.0.push(ch);
            }
        }

        fn execute(&mut self, byte: u8) {
            if byte == b'\n' {
                self.0.push('\n');
            }
        }
    }

    let mut plain = PlainText::default();
    vte::Parser::new().advance(&mut plain, stream.as_bytes());
    // Removing an escape or control character can rejoin fragments of a
    // secret. Mask the intact cleaned stream again before cutting any line.
    remask(&plain.0).map(std::borrow::Cow::Owned)
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::*;
    use crate::{protocol::RawRequest, response_finalize::DispatchOutcome};
    use cortexkit_role_tool_display::{
        canonical_body, schema::validate_detail, schema::validate_record, validate_write,
        DisplayWrite,
    };

    const MIB: usize = 1024 * 1024;

    fn bash_call(name: &str, stdout: &str, stderr: &str) -> (Vec<Publication>, String) {
        let (dir, root_id) = crate::subc::test_support::test_root(name);
        let root = dir.path();
        std::fs::write(root.join("stdout.txt"), stdout).unwrap();
        std::fs::write(root.join("stderr.txt"), stderr).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.into()),
                storage_dir: Some(root.join("storage")),
                experimental_bash_background: true,
                ..crate::config::Config::default()
            },
        );
        ctx.set_harness(crate::harness::Harness::Opencode);
        ctx.update_config(|config| {
            config.bash.changed_files = crate::config::BashChangedFiles::Off;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let mut route = crate::subc::test_support::route_identity(&root_id, name);
        let data = Arc::get_mut(&mut route.0).unwrap();
        data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
        if let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut data.spawn_principal
        {
            *principal_id = Some("reserved:broca".into());
        }
        let args = json!({"command":"cat stdout.txt; cat stderr.txt >&2", "compressed":false, "wait":true});
        let mut call = subc_protocol::tool_call::ToolCallRequest::new("bash", args.clone());
        call.call_key = Some(name.into());
        call.schema_pin = crate::subc::tool_views::SHIPPED
            .keys()
            .find(|pin| crate::subc::tool_views::has_bash_tail(pin))
            .cloned();
        assert!(call.schema_pin.is_some());
        let key = crate::subc::tool_provider::LedgerEdge::key(&route, name);
        TEST_SINK.with(|sink| sink.replace(Some(Vec::new())));
        register(&key, &route, &call);
        let _active = enter(Some(&key));
        let req = RawRequest {
            id: name.into(),
            command: "bash".into(),
            params: args.clone(),
            lsp_hints: None,
            session_id: Some(name.into()),
        };
        let spawn = crate::commands::bash::handle(&req, &ctx);
        assert!(spawn.success, "{:?}", spawn.data);
        let task = spawn.data["task_id"].as_str().unwrap().to_owned();
        let mut response =
            match crate::commands::bash_orchestrate::build_bash_outcome(&req, &ctx, spawn) {
                DispatchOutcome::Immediate(response) => response,
                DispatchOutcome::Deferred(mut pending) => {
                    let deadline = Instant::now() + std::time::Duration::from_secs(30);
                    loop {
                        if let Some(response) = (pending.poll)(&ctx) {
                            break response;
                        }
                        assert!(Instant::now() < deadline, "bash fixture did not finish");
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            };
        assert!(response.success, "{:?}", response.data);
        let registry = ctx.bash_background();
        registry.capture_display_reply_for_task(&task, response.data["status"].as_str());
        reply(&key, false, false, None);
        let publications = TEST_SINK.with(|sink| sink.replace(None).unwrap());
        registry.shutdown();
        for item in &publications {
            assert!(!item.body.to_string().contains(root.to_str().unwrap()));
        }

        // Hold measurement and the fixture's temporary artifact location
        // fixed before rendering the wire reply.
        for name in ["duration_ms", "elapsed_ms"] {
            if let Some(value) = response.data.get_mut(name) {
                *value = json!(0);
            }
        }
        if response.data["output_path"].is_string() {
            response.data["output_path"] = json!("$OUTPUT_PATH");
        }
        let format = crate::subc_format::FormatContext::from_tool_call("bash", &args, root);
        let result = crate::run_tool_call::finish_tool_call_response(
            "bash", &format, response, false, None, None,
        );
        let frame = crate::subc::wire::build_tool_response_frame(
            crate::subc::PROTOCOL_VERSION,
            crate::subc::route_key(1, 1),
            1,
            subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
            &result,
            crate::subc::BindTrust::FirstParty,
        )
        .unwrap();
        // The task ID also appears in the handler's formatted output footer.
        let body = std::str::from_utf8(&frame.frame.body).unwrap();
        (publications, body.replace(&task, "bash-fixed"))
    }

    fn sample(size: usize, first: &str, last: &str) -> String {
        let line = "escaped \" \\ é characters\n";
        let bytes = size - first.len() - last.len() - 3;
        format!(
            "{first}\n{}{}\n{last}\n",
            line.repeat(bytes / line.len()),
            "x".repeat(bytes % line.len())
        )
    }

    #[test]
    fn registered_bash_keeps_exact_stream_ends_at_both_limits() {
        let stdout = sample(5 * MIB, "OUT-BEGIN", "OUT-END");
        let stderr = sample(MIB, "ERR-BEGIN", "ERR-END");
        assert_eq!((stdout.len(), stderr.len()), (5 * MIB, MIB));
        let (writes, _) = with_detail_byte_limit_for_test(MIB as u64, || {
            bash_call("large-bash-ends", &stdout, &stderr)
        });
        let record = writes
            .iter()
            .find(|item| item.kind == DisplayKind::Record)
            .unwrap();
        let detail = writes
            .iter()
            .find(|item| item.kind == DisplayKind::Detail)
            .unwrap();
        assert_eq!(record.body["outputBytes"], 6 * MIB);
        validate_record(record.body.as_object().unwrap(), &records::bash_schema()).unwrap();
        validate_write(
            &DisplayWrite::new(
                record.identity.runner.clone(),
                &record.identity.call_key,
                record.kind.clone(),
                &record.identity.schema_pin,
                records::object(record.body.clone()),
            ),
            &outbox::ceilings(),
        )
        .unwrap();
        assert_eq!(detail.body["truncated"], true);
        let mut body = detail.body.clone();
        for limit in [MIB, 32 * 1024] {
            body =
                records::cut_detail(body, limit).expect("bash detail must survive the final cut");
            let object = body.as_object().unwrap();
            validate_detail(object).unwrap();
            let bytes = validate_write(
                &DisplayWrite::new(
                    detail.identity.runner.clone(),
                    &detail.identity.call_key,
                    detail.kind.clone(),
                    &detail.identity.schema_pin,
                    object.clone(),
                ),
                &outbox::ceilings(),
            )
            .unwrap();
            assert_eq!(canonical_body(object).unwrap(), bytes);
            assert!(bytes.len() <= limit);
            let mut omitted_bytes = 0;
            let mut omitted_lines = 0;
            for (name, end_name, original, first, last) in [
                ("stdout", "stdoutEnd", &stdout, "OUT-BEGIN\n", "OUT-END\n"),
                ("stderr", "stderrEnd", &stderr, "ERR-BEGIN\n", "ERR-END\n"),
            ] {
                let start = body[name].as_str().unwrap();
                let end = body[end_name].as_str().unwrap();
                assert!(start.starts_with(first) && original.starts_with(start));
                assert!(end.ends_with(last) && original.ends_with(end));
                assert!(end.len() <= 64 * 1024);
                assert!(start.len() + end.len() < original.len());
                let middle = &original[start.len()..original.len() - end.len()];
                omitted_bytes += middle.len();
                omitted_lines += middle.matches('\n').count();
            }
            assert_eq!(body["omittedBytes"], omitted_bytes);
            assert_eq!(body["omittedLines"], omitted_lines);
        }
    }

    #[test]
    fn registered_bash_reply_matches_the_pre_cut_golden() {
        let stdout = "stdout first\nstdout last\n";
        let stderr = "stderr first\nstderr last\n";
        let (writes, reply) = bash_call("bash-wire-golden", stdout, stderr);
        let detail = writes
            .iter()
            .find(|item| item.kind == DisplayKind::Detail)
            .unwrap();
        let legacy = json!({"schema":"aft/bash-detail/1", "revision":1, "phase":"foreground_finished", "stdout":stdout, "stderr":stderr});
        assert_eq!(detail.body, legacy);
        assert_eq!(
            records::cut_detail(detail.body.clone(), 32 * 1024),
            Some(legacy)
        );
        // Captured with the original Bash producer. Only the fixture's task
        // ID, temporary artifact path and duration are normalized.
        let golden = r#"{"content":[{"type":"text","text":"stdout first\nstdout last\nstderr first\nstderr last\n[task bash-fixed]"}],"isError":false,"structuredContent":{"id":"bash-wire-golden","success":true,"output":"stdout first\nstdout last\nstderr first\nstderr last\n[task bash-fixed]","task_id":"bash-fixed","status":"completed","mode":"pipes","exit_code":0,"output_preview":"stdout first\nstdout last\nstderr first\nstderr last\n","output_truncated":false,"truncated":false,"output_path":"$OUTPUT_PATH","timed_out":false,"duration_ms":0,"text":"stdout first\nstdout last\nstderr first\nstderr last\n[task bash-fixed]"}}"#;
        assert_eq!(reply, golden);
    }
}
