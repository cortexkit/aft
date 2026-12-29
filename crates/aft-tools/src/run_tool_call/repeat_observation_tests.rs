use std::sync::{Arc, Mutex};

use super::*;
use crate::protocol::BgTaskStatus;

#[derive(Debug, Default)]
struct RepeatNotices(Mutex<Vec<Option<&'static str>>>);

impl aft_base::pending_notices::NoticeSink for RepeatNotices {
    fn send(&self, notice: &Notice) {
        self.0
            .lock()
            .unwrap()
            .push(notice.template.as_ref().map(|(id, _)| *id));
    }
}

fn repeat_context() -> (tempfile::TempDir, AppContext) {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    (temp, ctx)
}

fn assert_direct_status_repeats(status_reply: impl Fn() -> Response) {
    let (_temp, ctx) = repeat_context();
    let notices = Arc::new(RepeatNotices::default());
    let start = Instant::now();
    for index in 0..3 {
        let now = start + Duration::from_secs(16 * index);
        let observe = |tool: &str, args: Value, mut response: Response, body: &str| {
            response.notices.route = Some(notices.clone());
            let mut text = body.to_owned();
            RepeatObservation::for_agent_call("owner", tool, &args, false, false, true)
                .unwrap()
                .observe_at(&ctx, &mut response, &mut text, now);
            assert_eq!(text, body, "routed notices do not modify the tool text");
            std::mem::take(&mut *notices.0.lock().unwrap())
        };
        let sent = observe(
            "bash_status",
            json!({"taskId": "task-1"}),
            status_reply(),
            "stable task snapshot",
        );
        if index == 2 {
            assert_eq!(sent, [Some(crate::response_finalize::IDENTICAL)]);
        } else {
            assert!(sent.is_empty(), "unexpected repeat notice at call {index}");
        }
        assert!(observe(
            "bash",
            json!({"command": format!("sleep {}", index + 1)}),
            Response::success("shell", json!({})),
            "shell output",
        )
        .is_empty());
    }
}

#[test]
fn direct_status_repeats_warn_for_running_and_terminal_tasks() {
    for status in [
        BgTaskStatus::Running,
        BgTaskStatus::Completed,
        BgTaskStatus::Failed,
    ] {
        assert_direct_status_repeats(|| Response::success("status", json!({"status": status})));
    }
}

#[test]
fn direct_status_lookup_error_repeats_still_warn() {
    assert_direct_status_repeats(|| {
        Response::error_with_data(
            "status",
            "artifact_refused",
            "artifact read refused",
            json!({"status": BgTaskStatus::Completed}),
        )
    });
}

#[test]
fn reported_shell_file_changes_do_not_get_a_repeat_notice() {
    let (_temp, ctx) = repeat_context();
    let notices = Arc::new(RepeatNotices::default());
    let start = Instant::now();
    for (tool, report) in [
        (
            "bash",
            json!({"files": [{"path": "out.txt", "status": "modified"}]}),
        ),
        (
            "powershell",
            json!({"files": [], "changed_files_list_envelope": {"total": {"kind": "at_least", "value": 1}}}),
        ),
    ] {
        let observe = |seconds, report| {
            let args = json!({"command": "run generator"});
            let mut response = Response::success("shell", json!({"_bash_changed_files": report}));
            response.notices.route = Some(notices.clone());
            RepeatObservation::for_agent_call(tool, tool, &args, false, false, true)
                .unwrap()
                .observe_at(
                    &ctx,
                    &mut response,
                    &mut "generator output".into(),
                    start + Duration::from_secs(seconds),
                );
            std::mem::take(&mut *notices.0.lock().unwrap())
        };
        let no_changes = json!({"files": []});
        assert!(observe(0, no_changes.clone()).is_empty());
        assert!(observe(16, no_changes.clone()).is_empty());
        assert_eq!(
            observe(32, no_changes.clone()),
            [Some(crate::response_finalize::IDENTICAL)]
        );
        assert!(observe(48, report).is_empty(), "{tool} reported changes");
        assert!(
            observe(64, no_changes).is_empty(),
            "{tool} must start a new history after the write"
        );
    }
}

#[test]
fn consent_permission_rounds_do_not_enter_the_repeat_history() {
    use crate::access_policy::{ask_route_guard, AskRoute, ACCESS_ASK_REQUIRED};
    let (temp, ctx) = repeat_context();
    let root = temp.path();
    let path = root.join("reply.txt");
    std::fs::write(&path, "stable output\n").unwrap();
    let arguments = json!({"path":path});
    let format = crate::subc_format::FormatContext::from_tool_call("read", &arguments, root);
    ctx.repeat_breaker().set_min_span_for_test(Duration::ZERO);
    let _route = ask_route_guard(Some(AskRoute::Consent {
        once: Vec::new(),
        launch: None,
    }));
    for call in 0..3 {
        let tool_ctx = ToolCallContext {
            request_id: format!("consent-round-{call}"),
            project_root: root.to_owned(),
            ..Default::default()
        };
        for needed in ["file", "folder"] {
            let ToolCallOutcome::Unary(question) = run_tool_call(
                "read",
                arguments.clone(),
                &format,
                &tool_ctx,
                &ctx,
                &|request, _| {
                    Response::error(
                        request.id,
                        ACCESS_ASK_REQUIRED,
                        format!("Ask for access to the {needed}"),
                    )
                },
                None,
                None,
            );
            assert_eq!(question.response.data["code"], ACCESS_ASK_REQUIRED);
            assert!(
                !question.text.contains("<system-reminder>"),
                "questions must not send a repeat notice: {}",
                question.text
            );
        }
        let ToolCallOutcome::Unary(result) = run_tool_call(
            "read",
            arguments.clone(),
            &format,
            &tool_ctx,
            &ctx,
            &|request, ctx| crate::commands::read::handle_read(&request, ctx),
            None,
            None,
        );
        assert!(result.response.success, "{:?}", result.response.data);
        if call == 2 {
            assert!(
                result
                    .text
                    .contains(crate::response_finalize::IDENTICAL_OBSERVATION),
                "{}",
                result.text
            );
        } else {
            assert!(
                !result.text.contains("<system-reminder>"),
                "the question must not count as another reply: {}",
                result.text
            );
        }
    }
}

#[test]
fn inline_repeat_is_only_in_the_reply_and_leaves_other_notices_pending() {
    let (_temp, ctx) = repeat_context();
    let notices = Arc::new(RepeatNotices::default());
    let start = Instant::now();
    for call in 0..3 {
        let mut response = Response::success("read", json!({}));
        response.notices.route = Some(notices.clone());
        response
            .notices
            .items
            .push(Notice::diagnostic("another notice".into()));
        let mut text = "stable output".into();
        RepeatObservation::for_agent_call(
            "personal",
            "read",
            &json!({"path":"file.txt"}),
            false,
            false,
            false,
        )
        .unwrap()
        .with_inline_delivery(true)
        .observe_at(
            &ctx,
            &mut response,
            &mut text,
            start + Duration::from_secs(call * 16),
        );
        assert_eq!(
            text.matches(crate::response_finalize::IDENTICAL_OBSERVATION)
                .count(),
            usize::from(call == 2)
        );
        assert!(
            notices.0.lock().unwrap().is_empty(),
            "the repeat must not be sent separately"
        );
        assert_eq!(
            response.notices.items.len(),
            1,
            "another notice is still pending"
        );
    }
}
