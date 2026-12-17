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
