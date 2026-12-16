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

fn assert_status_repeats(
    run_ids: [Option<&str>; 3],
    status_reply: impl Fn() -> Response,
    warn_on_third: bool,
) {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let notices = Arc::new(RepeatNotices::default());
    let start = Instant::now();
    for (index, run_id) in run_ids.into_iter().enumerate() {
        let now = start + Duration::from_secs(16 * index as u64);
        let observe = |tool: &str, args: Value, mut response: Response, body: &str| {
            response.notices.route = Some(notices.clone());
            let mut text = body.to_owned();
            RepeatObservation::for_agent_call("owner", tool, &args, false, false, true)
                .unwrap()
                .observe_with_run_at(&ctx, &mut response, &mut text, run_id, now);
            assert_eq!(text, body, "routed notices do not modify the tool text");
            std::mem::take(&mut *notices.0.lock().unwrap())
        };
        let sent = observe(
            "bash_status",
            json!({"taskId": "task-1"}),
            status_reply(),
            "stable task snapshot",
        );
        if warn_on_third && index == 2 {
            assert_eq!(sent, [Some(crate::response_finalize::IDENTICAL)]);
        } else {
            assert!(
                sent.is_empty(),
                "unexpected repeat notice in run {run_id:?}"
            );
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

const DISTINCT_RUNS: [Option<&str>; 3] = [Some("run-1"), Some("run-2"), Some("run-3")];

fn completed_status() -> Response {
    Response::success(
        "status",
        json!({"status": BgTaskStatus::Completed, "exit_code": 0}),
    )
}

#[test]
fn terminal_status_repeats_do_not_accumulate_across_codemode_runs() {
    assert_status_repeats(DISTINCT_RUNS, completed_status, false);
    assert_status_repeats(
        DISTINCT_RUNS,
        || {
            Response::success(
                "status",
                json!({"status": BgTaskStatus::Failed, "exit_code": 1}),
            )
        },
        false,
    );
}

#[test]
fn terminal_status_repeats_still_warn_within_one_codemode_run() {
    assert_status_repeats([Some("run-1"); 3], completed_status, true);
}

#[test]
fn in_flight_status_repeats_still_warn_across_codemode_runs() {
    assert_status_repeats(
        DISTINCT_RUNS,
        || {
            Response::success(
                "status",
                json!({"status": BgTaskStatus::Running, "exit_code": null}),
            )
        },
        true,
    );
}

#[test]
fn terminal_status_repeats_still_warn_outside_codemode() {
    assert_status_repeats([None; 3], completed_status, true);
}

#[test]
fn status_lookup_error_repeats_still_warn_across_codemode_runs() {
    assert_status_repeats(
        DISTINCT_RUNS,
        || {
            Response::error_with_data(
                "status",
                "artifact_refused",
                "artifact read refused",
                json!({"status": BgTaskStatus::Completed}),
            )
        },
        true,
    );
}
