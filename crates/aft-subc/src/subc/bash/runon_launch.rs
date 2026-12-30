//! What a `runon` call answers while its build server takes the job in.

use super::*;

pub(super) async fn warn_if_runon_capture_missing(
    registry: crate::bash_background::BgTaskRegistry,
    task_id: String,
    session: String,
    response: Response,
) -> Response {
    let fallback = copy_response(&response);
    tokio::task::spawn_blocking(move || {
        crate::commands::bash_orchestrate::with_runon_capture_state(
            &registry, &task_id, &session, response,
        )
    })
    .await
    .unwrap_or(fallback)
}

/// Chooses a launch reply from state observed after dispatch returns. An accepted
/// background task gets a fresh task-handle response instead of reusing an older
/// `starting` response; foreground calls keep their normal wait path.
pub(super) fn settled_runon_launch_reply(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    if registry.runon_inputs_captured(task_id, session) == Some(true) {
        if let Some(snapshot) = registry
            .observed_status(
                task_id,
                session,
                crate::bash_background::output::RUNNING_OUTPUT_PREVIEW_BYTES,
            )
            .filter(|snapshot| snapshot.remote_refusal.is_some())
        {
            let now = Instant::now();
            return match crate::commands::bash_orchestrate::decide_bash_step(
                snapshot,
                now,
                false,
                false,
                now,
                &response.id,
            ) {
                crate::commands::bash_orchestrate::BashStep::Done(reply) => Some(reply),
                _ => None,
            };
        }
        return background_runon.then(|| {
            let line = registry
                .runon_launch_state(task_id, session)
                .and_then(|launch| launch.admission_note);
            crate::commands::bash_orchestrate::with_waiting_line(
                accepted_runon_launch_reply(registry.remote_progress(task_id, session), response),
                line,
            )
        });
    }
    // Without Accepted, a task that already ended (refused, failed, outcome
    // unknown, killed) reports that saved outcome; only a live task says
    // `starting`.
    Some(crate::commands::bash_orchestrate::runon_uncaptured_reply(
        registry, task_id, session, response,
    ))
}

pub(super) fn accepted_runon_launch_reply(
    progress: Option<crate::bash_background::registry::remote::RemoteProgress>,
    response: &Response,
) -> Response {
    let mut reply = copy_response(response);
    let admission_note = reply.data["remote_admission_note"]
        .as_str()
        .map(str::to_owned);
    if let Some(data) = reply.data.as_object_mut() {
        data.remove("remote_admission_note");
        data.remove("remote_phase_note");
    }
    reply.data["status"] = json!("running");
    if let Some(progress) = progress {
        let phase = progress.phase.tag();
        reply.data["phase"] = json!(phase);
        reply.data["remote_phase"] = json!(phase);
        reply.data["remote_job_id"] = progress
            .job_id
            .map(|job_id| json!(job_id.to_string()))
            .unwrap_or(Value::Null);
    }
    let output_field =
        if reply.data.get("output").is_none() && reply.data.get("output_preview").is_some() {
            "output_preview"
        } else {
            "output"
        };
    if let Some(output) = reply.data[output_field].as_str() {
        let mut output = output.to_owned();
        for warning in [
            REMOTE_INPUT_CAPTURE_WARNING,
            REMOTE_INPUTS_COPIED_NOTE,
            admission_note.as_deref().unwrap_or(""),
            REMOTE_ADMISSION_PENDING_NOTE,
        ] {
            if let Some(prefix) = output.strip_suffix(warning) {
                output = prefix.trim_end_matches('\n').to_owned();
            }
        }
        reply.data[output_field] = json!(output);
    }
    reply
}

/// A deadline cannot wait for the blocking pool or task/artifact locks. Remote
/// commits publish this small in-memory projection before releasing task state,
/// so a delayed read never turns a saved Accepted or refusal into `starting`.
pub(super) fn cached_runon_launch_reply(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    let mut inputs_copied = false;
    if let Some(launch) = registry.runon_launch_state(task_id, session) {
        inputs_copied = launch.inputs_copied;
        if let Some(terminal) = launch.terminal {
            let now = Instant::now();
            if let crate::commands::bash_orchestrate::BashStep::Done(reply) =
                crate::commands::bash_orchestrate::decide_bash_step(
                    terminal,
                    now,
                    false,
                    false,
                    now,
                    &response.id,
                )
            {
                return Some(reply);
            }
        }
        if launch.accepted {
            return background_runon.then(|| {
                crate::commands::bash_orchestrate::with_waiting_line(
                    accepted_runon_launch_reply(Some(launch.progress), response),
                    launch.admission_note,
                )
            });
        }
        if let Some(note) = launch.admission_note {
            let mut reply = copy_response(response);
            reply.data["remote_admission_note"] = json!(note);
            return Some(with_input_advice(&reply, inputs_copied));
        }
    }
    Some(with_input_advice(response, inputs_copied))
}

/// The launch reply when a deadline or module drain ends the capture wait.
/// Read the published launch state without waiting for task locks or the
/// blocking pool: accepted foreground calls keep their normal wait path,
/// accepted background calls get a refreshed task handle, and saved refusals
/// remain errors.
pub(super) async fn unsettled_runon_launch_reply(
    registry: crate::bash_background::BgTaskRegistry,
    task_id: String,
    session: String,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    cached_runon_launch_reply(&registry, &task_id, &session, response, background_runon)
}

/// The least time one capture-state read gets, even when the capture deadline
/// has already passed before the read starts (a slow dispatch can use up the
/// whole budget). Without it the first read after a late start always lost the
/// race against an expired deadline and answered with the capture warning for
/// a job the runner had already accepted. A read still stuck after this long
/// is treated as unreadable.
pub(super) const RUNON_CAPTURE_READ_GRACE: Duration = Duration::from_secs(1);

/// Added to the promotion reply of a foreground `runon` call whose window
/// closed before the runner accepted the job.
pub(super) const REMOTE_ADMISSION_PENDING_NOTE: &str = "The remote job is queued for remote admission: the runner has not accepted it yet. It was not killed and keeps going, and its completion arrives on this task, so do not rerun the command.";

/// The reply for a runon task handed to the background before the runner has
/// accepted it. Foreground calls reach this at the end of their wait window;
/// explicit background calls reach it as soon as the task is registered and
/// keep background launch wording rather than claiming a foreground wait. Both
/// show the latest admission progress, or the admission-pending note if none
/// arrived. Every other reply passes through unchanged:
/// a finished or refused task, an accepted job, or a reply returned early because
/// AFT is restarting.
pub(super) fn foreground_runon_reply(
    response: Response,
    window_end: Option<Instant>,
    background_runon: bool,
    cancel: &BashWaitCancel,
    timeout: Option<u64>,
    window_ms: u64,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> (Response, bool) {
    if (!background_runon && window_end.is_none_or(|end| Instant::now() < end))
        || cancel.drain.is_active()
        || !response.success
        || response.data["status"] != "starting"
    {
        return (response, false);
    }
    let Some(task_id) = response.data["task_id"].as_str() else {
        return (response, false);
    };
    let guidance = if background_runon {
        crate::commands::bash_orchestrate::format_background_launch(
            task_id,
            false,
            worker_session,
            bash_watch_available,
            hints,
        )
    } else {
        crate::commands::bash_orchestrate::format_promotion_message(
            task_id,
            timeout,
            window_ms,
            worker_session,
            bash_watch_available,
            hints,
        )
    };
    let admission_note = response.data["remote_admission_note"]
        .as_str()
        .unwrap_or(REMOTE_ADMISSION_PENDING_NOTE);
    let reply = Response::success(
        &response.id,
        json!({
            "output": format!("{guidance}\n{admission_note}"),
            "remote_admission_note": response.data["remote_admission_note"],
            "task_id": task_id,
            "status": "starting",
            "remote_phase": crate::bash_background::registry::remote::RemotePhase::Submitting.tag(),
            "remote_job_id": Value::Null,
        }),
    );
    let inputs_copied = response.data["output"]
        .as_str()
        .is_some_and(|output| output.ends_with(REMOTE_INPUTS_COPIED_NOTE));
    (with_input_advice(&reply, inputs_copied), !background_runon)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn await_runon_launch_reply(
    registry: crate::bash_background::BgTaskRegistry,
    session: &str,
    response: &Response,
    deadline: Option<Instant>,
    cancel: &BashWaitCancel,
    claim: &drain::BashCallClaim,
    server_completion: bool,
    reply_deadline: Option<Instant>,
    background_runon: bool,
    reply_budget: crate::blocking_wait::ReplyBudget,
) -> Option<Response> {
    let deadline = deadline?;
    let task_id = response.data.get("task_id")?.as_str()?.to_owned();
    let capture = async {
        if background_runon {
            return cached_runon_launch_reply(&registry, &task_id, session, response, true);
        }
        loop {
            let observed_registry = registry.clone();
            let observed_task = task_id.clone();
            let observed_session = session.to_owned();
            let launch = copy_response(response);
            // Task-state and artifact access can block on disk or mutexes. Keep it
            // off the frame runtime and release every lock before polling again.
            // Wait for the worker to settle before reading a terminal state, so a
            // refusal is rendered from what the worker finished recording.
            let observation = tokio::task::spawn_blocking(move || {
                (observed_registry.runon_launch_pending(&observed_task, &observed_session)
                    != Some(true))
                .then(|| {
                    settled_runon_launch_reply(
                        &observed_registry,
                        &observed_task,
                        &observed_session,
                        &launch,
                        background_runon,
                    )
                })
            });
            let read_deadline = if background_runon {
                reply_budget.now() + Duration::from_millis(100)
            } else {
                deadline.max(reply_budget.now() + RUNON_CAPTURE_READ_GRACE)
            };
            match reply_budget.timeout_at(read_deadline, observation).await {
                Ok(Ok(Some(reply))) => return reply,
                Ok(Ok(None)) if background_runon => {
                    return Some(with_capture_warning(response));
                }
                Ok(Ok(None)) if reply_budget.now() < deadline => {
                    // tool-provider CONTRACT.md §4.4: a completed pending-state
                    // read proves the local supervisor of the remote job is live.
                    if let Some(progress) = &cancel.keepalive {
                        progress.report();
                    }
                    reply_budget
                        .sleep_until((reply_budget.now() + Duration::from_millis(20)).min(deadline))
                        .await;
                }
                // The state read itself overran the deadline and its grace;
                // reading it again could block the reply just as long.
                Err(_) => {
                    return cached_runon_launch_reply(
                        &registry,
                        &task_id,
                        session,
                        response,
                        background_runon,
                    )
                }
                _ => {
                    return unsettled_runon_launch_reply(
                        registry.clone(),
                        task_id.clone(),
                        session.to_owned(),
                        response,
                        background_runon,
                    )
                    .await;
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = claim.module_loop_claimed() => None,
        _ = cancel.cancelled() => None,
        _ = async { reply_budget.sleep_until(reply_deadline.unwrap()).await }, if reply_deadline.is_some() => cached_runon_launch_reply(&registry, &task_id, session, response, background_runon),
        _ = async {
            while !cancel.drain.is_active() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }, if !server_completion => unsettled_runon_launch_reply(
            registry.clone(),
            task_id.clone(),
            session.to_owned(),
            response,
            background_runon,
        )
        .await,
        reply = capture => reply,
    }
}
