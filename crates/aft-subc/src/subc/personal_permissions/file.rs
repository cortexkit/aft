//! Executor stages for personal file calls. No executor job waits for the host.

use super::*;
use crate::access_policy::{AskRoute, OutsideRoots};
use crate::commands::edit_approval::{self, Baseline};
use crate::subc::tool_dispatch::PlainToolRun;

pub(in crate::subc) struct Call {
    pub route: RouteChannel,
    pub corr: u64,
    pub call_key: Option<String>,
    pub request: RequestFrameMeta,
    pub identity: RouteIdentity,
    pub executor: Arc<Executor>,
    pub active: ActiveToolCalls,
    pub writer: WriterSender,
    pub metrics: Arc<DispatchPathMetrics>,
    pub connection: PersistentCancelSignal,
    pub drain: drain::ModuleDrainWindow,
    pub reply_limit: usize,
    pub shutdown: Arc<Notify>,
}

impl Call {
    fn live(&self) -> bool {
        !self.connection.is_cancelled()
            && !self.drain.is_active()
            && self
                .identity
                .personal_route_closed()
                .is_some_and(|closed| !closed.is_cancelled())
            && active_tool_call_is_registered(&self.active, self.route, self.corr)
    }

    async fn ask(&self, question: Question, final_question: bool) -> bool {
        let Some(closed) = self.identity.personal_route_closed() else {
            return false;
        };
        let draining = self.drain.begun();
        let expires_at = tokio::time::Instant::now() + QUESTION_LIMIT;
        let (registration, received) = bash_elicitation::reverse::register(
            &self.writer,
            self.route,
            reply_is_allow,
            Some(bash_elicitation::reverse::PersonalCall {
                corr: self.corr,
                final_question: final_question.then(|| Arc::clone(&self.active)),
                expires_at,
            }),
        );
        if !self.live() {
            return false;
        }
        let key = registration.0;
        let Ok(frame) = bash_elicitation::build_request_frame(
            self.request.ver,
            self.route,
            key.corr,
            self.request.flags,
            &question.body(self.corr, self.call_key.as_deref()),
        ) else {
            return false;
        };
        if send_reliable_writer_frame(
            &self.writer,
            &self.metrics,
            frame,
            "personal permission question",
        )
        .await
        .is_err()
        {
            return false;
        }
        let answer = tokio::select! {
            biased;
            answer = received => answer.ok(),
            _ = closed.cancelled() => None,
            _ = self.connection.cancelled() => None,
            _ = draining => None,
            _ = tokio::time::sleep_until(expires_at) => None,
        };
        drop(registration);
        if answer.is_none() {
            let _ = bash_elicitation::send_question_cancel(
                &self.writer,
                &self.metrics,
                self.request.ver,
                self.request.flags,
                key,
            )
            .await;
        }
        answer == Some(true)
    }

    fn extend_deadline(&mut self, elapsed: Duration) {
        self.request.deadline = self
            .request
            .deadline
            .map(|d| d.after_permission_wait(elapsed));
        if let Some(active) = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&(self.route, self.corr))
        {
            active.request.deadline = self.request.deadline;
        }
    }

    fn resubmit(
        &self,
        run: &PlainToolRun,
        lane: Lane,
        job: crate::context::ExecutorJob,
    ) -> oneshot::Receiver<Response> {
        resubmit_active_tool_call(
            &self.executor,
            &self.active,
            self.route,
            self.corr,
            run.identity.root.clone(),
            lane,
            run.request_id.clone(),
            &run.bare_name,
            job,
        )
    }
}

struct Preview {
    path: PathBuf,
    artifact: bool,
    baseline: Option<Baseline>,
}

fn prepare(
    run: &PlainToolRun,
    grants: Vec<AccessGrant>,
) -> (crate::context::ExecutorJob, oneshot::Receiver<Preview>) {
    let mut run = run.clone();
    let (sender, receiver) = oneshot::channel();
    run.tool_call_context.preview = true;
    let job = Box::new(move |ctx: &AppContext| {
        use crate::bash_background::task_identity_scope;
        let _task = task_identity_scope(Some(run.identity.task_identity()));
        let read = run.bare_name == "read";
        let outside_allow = ctx.request_outside_roots(&run.request_id) == OutsideRoots::Allow;
        let route = if outside_allow {
            AskRoute::Deny
        } else {
            AskRoute::Elicitation { once: grants }
        };
        let _budget = crate::bounded_io::enter(Some(tool_dispatch::tool_call_io_budget(
            tool_dispatch::plain_run_io_budget(0),
        )));
        call_policy::with_tool_call_policy(
            ctx,
            &run.identity,
            &run.request_id,
            route,
            run.bind_trust,
            &run.bare_name,
            run.arguments,
            |args| {
                let prepared = match prepare_tool_call(
                    &run.bare_name,
                    args,
                    &run.format_context,
                    &run.tool_call_context,
                    ctx,
                    None,
                ) {
                    Ok(prepared) => prepared,
                    Err(error) => return error.response,
                };
                let (request, _, _) = prepared.into_parts();
                let Some(path) = request.params["file"]
                    .as_str()
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                else {
                    return unavailable(&run.request_id);
                };
                if read {
                    if request.command != "read" || request.params.get("revision_ref").is_some() {
                        return unavailable(&run.request_id);
                    }
                    if let Err(error) =
                        ctx.validate_read_path(&request.id, &run.identity.session, &path)
                    {
                        return error;
                    }
                    let artifact = ctx
                        .bash_background()
                        .is_session_owned_artifact_path(&run.identity.session, &path);
                    let _ = sender.send(Preview {
                        path,
                        artifact,
                        baseline: None,
                    });
                    return Response::success(&run.request_id, json!({}));
                }
                if !matches!(request.command.as_str(), "write" | "batch") {
                    return unavailable(&run.request_id);
                }
                let (response, baseline) = edit_approval::capture(|| (run.dispatch)(request, ctx));
                if let Some(baseline) = baseline {
                    let _ = sender.send(Preview {
                        path,
                        artifact: false,
                        baseline: Some(baseline),
                    });
                }
                response
            },
            |result| result.unwrap_or_else(|error| error),
        )
    });
    (job, receiver)
}

pub(in crate::subc) fn dispatch(
    mut call: Call,
    mut run: PlainToolRun,
    lane: Lane,
    phase: PhaseTrace,
) {
    let (job, first_preview) = prepare(&run, Vec::new());
    let first = submit_active_tool_call(
        &call.executor,
        &call.active,
        call.route,
        call.corr,
        stop_session::key_for_route(&call.identity),
        run.identity.root.clone(),
        Lane::PureRead,
        run.request_id.clone(),
        RouteDetachPolicy::PersonalPending,
        &run.bare_name,
        call.request,
        job,
    );
    tokio::spawn(async move {
        let _task = ResponseTaskGuard::new(&call.metrics);
        let mut final_text = None;
        let response = run_file(
            &mut call,
            &mut run,
            lane,
            phase,
            first,
            first_preview,
            &mut final_text,
        )
        .await;
        if !claim_active_tool_call(&call.active, call.route, call.corr) {
            return;
        }
        let text = final_text.unwrap_or_else(|| {
            crate::subc_format::format_response_with_context(
                &run.bare_name,
                &response,
                &run.format_context,
            )
        });
        let fatal = note_fatal_panic_response(&response);
        let result = ToolCallResult { text, response };
        if let Ok(frame) = build_tool_response_frame_with_limit(
            call.request.ver,
            call.route,
            call.corr,
            call.request.flags,
            &result,
            call.identity.reply_policy(),
            call.reply_limit,
        ) {
            let _ = send_reliable_writer_frame(
                &call.writer,
                &call.metrics,
                frame,
                "personal tool response",
            )
            .await;
        }
        finish_active_tool_call(&call.active, call.route, call.corr);
        if fatal {
            signal_fatal_teardown(
                &call.writer,
                Some(call.route),
                call.request.ver,
                call.corr,
                &call.shutdown,
                &call.metrics,
            )
            .await;
        }
    });
}

async fn run_file(
    call: &mut Call,
    run: &mut PlainToolRun,
    lane: Lane,
    phase: PhaseTrace,
    first: oneshot::Receiver<Response>,
    first_preview: oneshot::Receiver<Preview>,
    final_text: &mut Option<String>,
) -> Response {
    let operation = if run.bare_name == "read" {
        "read"
    } else {
        "write"
    };
    let mut response = await_executor_response(first, run.request_id.clone()).await;
    let mut preview = first_preview.await;
    let mut grants = Vec::new();
    // A concrete path may need one outside-directory approval. If the approval no
    // longer covers it on recheck, do not approve a different target implicitly.
    if let Some(grant) = consent::requested_ask(&response) {
        let for_host = grant.clone();
        let Ok(question) = tokio::task::spawn_blocking(move || outside_question(&for_host)).await
        else {
            return unavailable(&run.request_id);
        };
        let started = Instant::now();
        if !call.ask(question, false).await {
            return declined(&run.request_id, operation, &grant.path.to_string_lossy());
        }
        call.extend_deadline(started.elapsed());
        if !call.live() {
            return unavailable(&run.request_id);
        }
        grants.push(grant);
        let (job, observed) = prepare(run, grants.clone());
        response = await_executor_response(
            call.resubmit(run, Lane::PureRead, job),
            run.request_id.clone(),
        )
        .await;
        preview = observed.await;
    }
    if !response.success {
        return if consent::requested_ask(&response).is_some() {
            unavailable(&run.request_id)
        } else {
            response
        };
    }
    let Ok(preview) = preview else {
        return unavailable(&run.request_id);
    };
    if !preview.artifact {
        let diff = if operation == "read" {
            None
        } else {
            let Some(diff) = response.data["preview_diff"].as_str() else {
                return unavailable(&run.request_id);
            };
            Some(diff)
        };
        let started = Instant::now();
        if !call
            .ask(
                file_question(&run.identity.project_root, &preview.path, diff),
                true,
            )
            .await
        {
            return declined(&run.request_id, operation, &preview.path.to_string_lossy());
        }
        call.extend_deadline(started.elapsed());
    } else if !call.live() {
        return unavailable(&run.request_id);
    }
    run.reply_deadline = call.request.deadline.map_or_else(
        || Instant::now() + Duration::from_secs(60),
        |deadline| deadline.at(),
    );
    run.io_budget =
        tool_dispatch::tool_call_io_budget(tool_dispatch::plain_run_io_budget(call.corr));
    let (done, details) = oneshot::channel();
    let job = run.job(AskRoute::Elicitation { once: grants }, phase, done);
    let (baseline, request_id) = (preview.baseline, run.request_id.clone());
    let job = Box::new(move |ctx: &AppContext| {
        if let Some(baseline) = baseline {
            if let Err(error) = baseline.check(&request_id) {
                return error;
            }
            edit_approval::approved(baseline, || job(ctx))
        } else {
            job(ctx)
        }
    });
    let response =
        await_executor_response(call.resubmit(run, lane, job), run.request_id.clone()).await;
    if consent::requested_ask(&response).is_some() {
        unavailable(&run.request_id)
    } else {
        *final_text = details.await.ok().map(|completion| completion.text);
        response
    }
}
