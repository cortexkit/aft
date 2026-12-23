//! Replies of a blocking bash call that reached the configured wait limit.

use super::*;

/// The reply a subc foreground wait hands back when the blocking cap fires
/// first: the command keeps running in the background under its task id. It is
/// built up front so the deadline path needs no task lock; the wait-limit
/// text is built without reading output so the reply says the output was not
/// read instead of claiming there is none.
///
/// A remote job can start after this is prepared, so both texts are ready and
/// the deadline takes the one that is true by then.
pub(super) struct BlockingCapHandoff {
    started: Response,
    not_started: Response,
}

impl BlockingCapHandoff {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare(
        registry: &crate::bash_background::BgTaskRegistry,
        task_id: &str,
        session_id: &str,
        request_id: &str,
        cap: u64,
        wait_limit_caller: WaitLimitCaller,
        bash_watch_available: bool,
        hints: BashHintNames,
    ) -> Self {
        let build = |not_started| {
            blocking_cap_handoff_response(
                registry,
                task_id,
                session_id,
                request_id,
                cap,
                wait_limit_caller,
                bash_watch_available,
                hints,
                not_started,
            )
        };
        Self {
            started: build(false),
            not_started: build(true),
        }
    }

    pub(super) fn choose(
        self,
        registry: &crate::bash_background::BgTaskRegistry,
        task_id: &str,
        session_id: &str,
    ) -> Response {
        if registry.runon_not_started(task_id, session_id) {
            self.not_started
        } else {
            self.started
        }
    }
}

/// The wait-limit text of a reply that did not read the task's output.
pub(super) fn unread_wait_limit_message(
    task_id: &str,
    cap: u64,
    caller: WaitLimitCaller,
    bash_watch_available: bool,
    hints: BashHintNames,
    not_started: bool,
) -> String {
    use crate::commands::bash_orchestrate as orchestrate;
    if not_started {
        orchestrate::format_not_started_wait_limit_message(
            task_id,
            cap,
            None,
            caller,
            bash_watch_available,
            hints,
        )
    } else {
        orchestrate::format_worker_wait_limit_message(
            task_id,
            cap,
            cap,
            None,
            caller,
            bash_watch_available,
            hints,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn blocking_cap_handoff_response(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session_id: &str,
    request_id: &str,
    cap: u64,
    wait_limit_caller: WaitLimitCaller,
    bash_watch_available: bool,
    hints: BashHintNames,
    not_started: bool,
) -> Response {
    let kill_note = crate::commands::bash_orchestrate::kill_deadline_note(
        registry,
        task_id,
        session_id,
        wait_limit_caller.is_worker(),
    );
    Response::success(
        request_id,
        json!({
            "output": format!(
                "{}\nKill deadline recorded at launch (worker waits may extend the default):{kill_note}",
                unread_wait_limit_message(
                    task_id, cap, wait_limit_caller, bash_watch_available, hints, not_started,
                ),
            ),
            "duration_ms": cap,
            "task_id": task_id,
            "status": "running",
        }),
    )
}
