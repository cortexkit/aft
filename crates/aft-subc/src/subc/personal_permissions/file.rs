//! Executor stages for personal file calls. No executor job waits for the host.

use super::bash_elicitation::reverse::Answer;
use super::*;
use crate::access_policy::AskRoute;
use crate::commands::edit_approval::{self, Baseline};
use crate::subc::tool_dispatch::PlainToolRun;

mod deferred;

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
    pub rust_analyzer_session: Option<crate::lsp::manager::RustAnalyzerSession>,
    pub permission_wait: Duration,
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
        self.answer(question, final_question).await == Answer::Allowed
    }

    async fn answer(&self, question: Question, final_question: bool) -> Answer {
        let Some(closed) = self.identity.personal_route_closed() else {
            return Answer::Refused;
        };
        let draining = self.drain.begun();
        let expires_at = tokio::time::Instant::now() + QUESTION_LIMIT;
        let accepts = if question.allow_without_screen(&self.identity.harness) {
            outside_reply_is_allow_on_pi
        } else {
            reply_is_allow
        };
        let (registration, received) = bash_elicitation::reverse::register(
            &self.writer,
            self.route,
            accepts,
            Some(bash_elicitation::reverse::PersonalCall {
                corr: self.corr,
                final_question: final_question.then(|| Arc::clone(&self.active)),
                expires_at,
                denied_by_rule: reply_is_rule_denial,
            }),
        );
        if !self.live() {
            return Answer::Refused;
        }
        let key = registration.0;
        let Ok(frame) = bash_elicitation::build_request_frame(
            self.request.ver,
            self.route,
            key.corr,
            self.request.flags,
            &question.body(self.corr, self.call_key.as_deref()),
        ) else {
            return Answer::Refused;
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
            return Answer::Refused;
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
        answer.unwrap_or(Answer::Refused)
    }

    fn extend_deadline(&mut self, elapsed: Duration) {
        self.permission_wait += elapsed;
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

    fn pending_again(&self) {
        if let Some(active) = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&(self.route, self.corr))
        {
            active.detach_policy = RouteDetachPolicy::PersonalPending;
        }
    }
}

struct Preview {
    questions: Vec<Question>,
    baseline: Option<Baseline>,
}

pub(in crate::subc) const ASK_RULES_ONLY: &str = "_personal_rules_only";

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
        let _config = run.identity.pin_personal_config(ctx);
        let read = run.bare_name == "read";
        let rules_only = outside_rules_only(
            ctx,
            &run.identity,
            &run.request_id,
            &run.bare_name,
            &run.arguments,
        );
        let route = AskRoute::Elicitation { once: grants };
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
                    args.clone(),
                    &run.format_context,
                    &run.tool_call_context,
                    ctx,
                    None,
                ) {
                    Ok(prepared) => prepared,
                    Err(error) => return error.response,
                };
                let (mut request, _, _) = prepared.into_parts();
                let root = &run.identity.project_root;
                let canonical_root = run.identity.root.as_path();
                let rule_filter = run
                    .read_rules
                    .as_ref()
                    .and_then(personal_read_rules::CallRules::filter);
                if let Some(refusal) = run
                    .read_rules
                    .as_ref()
                    .and_then(|rules| rules.check_named(&request))
                {
                    return refusal;
                }
                let safety_preview = match request.command.as_str() {
                    "undo" => Some("undo_preview"),
                    "restore_checkpoint" => Some("checkpoint_paths"),
                    "safety_purge" => Some("safety_purge_paths"),
                    _ => None,
                };
                if matches!(tool(&run.bare_name), Some(Tool::Arguments | Tool::Observe))
                    || (run.bare_name == "safety" && safety_preview.is_none())
                {
                    let mut outside = None;
                    let mut named_targets = Vec::new();
                    for target in questions::named_paths(&request) {
                        let authorized = match request.command.as_str() {
                            "delete_file" => ctx
                                .authorize_delete_location(&request.id, target.as_ref())
                                .map(|(_, resolved)| resolved),
                            "move_file" => ctx
                                .authorize_write_location(&request.id, target.as_ref())
                                .map(|(_, resolved)| resolved),
                            _ => ctx.validate_read_path(
                                &request.id,
                                &run.identity.session,
                                target.as_ref(),
                            ),
                        };
                        let resolved = match authorized {
                            Ok(resolved) => resolved,
                            Err(error) => {
                                let Some(grant) = consent::requested_ask(&error) else {
                                    return error;
                                };
                                // A hard refusal on any named path wins over all
                                // outside questions, even when it comes later.
                                outside.get_or_insert(error);
                                grant.path
                            }
                        };
                        if matches!(request.command.as_str(), "delete_file" | "move_file") {
                            named_targets.push((Path::new(target), resolved));
                        }
                    }
                    let mut questions = Vec::new();
                    if matches!(run.identity.harness.as_str(), "opencode" | "opencode2") {
                        let mut seen = Vec::new();
                        let mut named = questions::read_rule_paths(&request);
                        if rule_filter.is_some() && request.command == "outline" {
                            named.extend(request.params["directory"].as_str());
                            if request.params["files"] == true {
                                named.extend(request.params["file"].as_str());
                                named.extend(
                                    request.params["directories"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(Value::as_str),
                                );
                            }
                        }
                        for path in named {
                            let path = Path::new(path);
                            if seen.contains(&path) {
                                continue;
                            }
                            seen.push(path);
                            let closed_rule = rule_filter.is_some_and(|rules| {
                                personal_read_rules::closes_named(rules, path)
                            });
                            let verified =
                                ctx.validate_read_path(&request.id, &run.identity.session, path);
                            if let Err(error) = &verified {
                                // The host can deny a named path whether or not a file
                                // under that name exists. Don't expose the difference.
                                if !(closed_rule && error.data["code"] == "path_not_found")
                                    && (rules_only || consent::requested_ask(error).is_none())
                                {
                                    if closed_rule {
                                        return personal_read_rules::declined(&run.request_id);
                                    }
                                    return verified.unwrap_err();
                                }
                            }
                            if !matches!(request.command.as_str(), "inspect" | "outline")
                                || !request.params["ref"].is_null()
                                || aft_base::network_share::outside_allowance(path)
                                || !path.is_dir()
                                || closed_rule
                            {
                                let resolved = match verified {
                                    Ok(checked) => checked_read_location(path, checked),
                                    Err(error) => consent::requested_ask(&error)
                                        .map_or_else(|| path.to_path_buf(), |grant| grant.path),
                                };
                                questions.push(file_question(
                                    root,
                                    canonical_root,
                                    path,
                                    &resolved,
                                    None,
                                ));
                            }
                        }
                    }
                    let mut argument_question = questions::from_arguments(
                        &run.bare_name,
                        &args,
                        &request,
                        root,
                        canonical_root,
                        &named_targets,
                    );
                    let baseline = if request.command == "delete_file" && outside.is_none() {
                        match crate::commands::delete_file::preview_personal_delete(&request, ctx) {
                            Ok(observation) => {
                                if let Some(question) = &mut argument_question {
                                    question.metadata["count"] = json!(observation.entry_count());
                                }
                                Some(Baseline::Delete(observation))
                            }
                            Err(response) => return response,
                        }
                    } else {
                        None
                    };
                    questions.extend(argument_question);
                    if run.bare_name == "bash_write" {
                        questions.extend(questions::terminal_text(
                            &run.identity.harness,
                            &request,
                            &args,
                        ));
                    }
                    use crate::context::WorkerSearchTool;
                    let search_tool = match run.bare_name.as_str() {
                        "grep" => Some(WorkerSearchTool::Grep),
                        "glob" => Some(WorkerSearchTool::Glob),
                        "search" => Some(WorkerSearchTool::AftSearch),
                        _ => None,
                    };
                    if let Some(tool) = search_tool {
                        for path in questions::search_paths(&request.params) {
                            if let Err(error) = ctx.validate_search_path(
                                &request.id,
                                &run.identity.session,
                                Path::new(path),
                                tool,
                            ) {
                                if consent::requested_ask(&error).is_none() {
                                    return error;
                                }
                                outside.get_or_insert(error);
                            }
                        }
                    }
                    let _ = sender.send(Preview {
                        questions,
                        baseline,
                    });
                    return outside
                        .unwrap_or_else(|| Response::success(&run.request_id, json!({})));
                }
                if read {
                    if request.command != "read" {
                        return unavailable(&run.request_id);
                    }
                    let Some(path) = request.params["file"].as_str().map(PathBuf::from) else {
                        return unavailable(&run.request_id);
                    };
                    if !path.is_absolute() {
                        let Some(question) = questions::resource_read(&path.to_string_lossy())
                        else {
                            return unavailable(&run.request_id);
                        };
                        let _ = sender.send(Preview {
                            questions: vec![question],
                            baseline: None,
                        });
                        return Response::success(&run.request_id, json!({}));
                    }
                    let resolved =
                        match ctx.validate_read_path(&request.id, &run.identity.session, &path) {
                            Ok(checked) => checked_read_location(&path, checked),
                            Err(error) => return error,
                        };
                    let artifact = ctx
                        .bash_background()
                        .is_session_owned_artifact_path(&run.identity.session, &path);
                    let _ = sender.send(Preview {
                        questions: (!artifact)
                            .then(|| file_question(root, canonical_root, &path, &resolved, None))
                            .into_iter()
                            .collect(),
                        baseline: None,
                    });
                    return Response::success(&run.request_id, json!({}));
                }
                let command = request.command.clone();
                let params = request.params.clone();
                if let Some(preview) = safety_preview {
                    request.command = preview.into();
                } else if !matches!(
                    command.as_str(),
                    "write"
                        | "batch"
                        | "edit_match"
                        | "edit_symbol"
                        | "apply_patch"
                        | "hashline_edit"
                ) {
                    return unavailable(&run.request_id);
                }
                let preflight = if command == "hashline_edit" {
                    let mut preflight = request.clone();
                    preflight.command = "hashline_preflight".into();
                    preflight
                        .params
                        .as_object_mut()
                        .expect("translated hashline params")
                        .remove("preview");
                    let response = persistence::history::run_dispatch(
                        &run.identity,
                        ctx,
                        preflight,
                        &run.dispatch,
                    );
                    if !response.success {
                        return response;
                    }
                    Some(response)
                } else {
                    None
                };
                let (response, baseline) = edit_approval::capture(|| {
                    persistence::history::run_dispatch(&run.identity, ctx, request, &run.dispatch)
                });
                if !response.success {
                    return response;
                }
                let subject = preflight
                    .as_ref()
                    .map_or(&response.data, |preflight| &preflight.data);
                let remote = questions::github(
                    &run.identity.harness,
                    &command,
                    &params,
                    &response.data,
                    subject,
                );
                let baseline = if safety_preview.is_some() {
                    let mut paths = subject["paths"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(PathBuf::from)
                        .collect::<Vec<_>>();
                    for path in &paths {
                        if let Err(error) = ctx.validate_write_location(&run.request_id, path) {
                            return error;
                        }
                    }
                    // History preflight only selects backups. Check for an open
                    // Office file before asking to restore it, not just at install.
                    if matches!(command.as_str(), "undo" | "restore_checkpoint")
                        && subject["undo_unavailable"] != true
                    {
                        use aft_base::office_lock::{check_office_lock, OfficeWrite};
                        for path in &paths {
                            if let Err(error) = check_office_lock(path, OfficeWrite::Restore) {
                                return Response::from_error(&run.request_id, &error);
                            }
                        }
                    }
                    paths.sort();
                    paths.dedup();
                    if command == "safety_purge" {
                        Some(Baseline::Paths(paths))
                    } else {
                        baseline
                    }
                } else {
                    baseline
                };
                if let Some(baseline) = baseline {
                    let question = remote.or_else(|| {
                        questions::mutation(
                            root,
                            canonical_root,
                            &command,
                            &params,
                            subject,
                            response.data["preview_diff"].as_str(),
                            &baseline,
                        )
                    });
                    if let Some(question) = question {
                        let _ = sender.send(Preview {
                            questions: vec![question],
                            baseline: Some(baseline),
                        });
                    }
                }
                // Only the permission question sent to the host carries the
                // preview text. The executor reply only reports completion.
                Response::success(&run.request_id, json!({}))
            },
            |result| {
                let mut response = result.unwrap_or_else(|error| error);
                if rules_only && consent::requested_ask(&response).is_some() {
                    response.data[ASK_RULES_ONLY] = json!(true);
                }
                response
            },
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
        let mut completion = None;
        let mut response = run_file(
            &mut call,
            &mut run,
            lane,
            phase,
            first,
            first_preview,
            &mut completion,
        )
        .await;
        // A yes covers the preview, not a later edit to the file. Generate
        // the next preview outside the lane that performs writes.
        let retries = if run.bare_name == "delete"
            || (run.bare_name == "safety"
                && matches!(run.arguments["op"].as_str(), Some("undo" | "restore")))
        {
            2
        } else {
            3
        };
        for _ in 0..retries {
            if response.data["code"] != edit_approval::STALE_APPROVAL || !call.live() {
                break;
            }
            completion = None;
            call.pending_again();
            let (job, preview) = prepare(&run, Vec::new());
            let rx = call.resubmit(&run, Lane::PureRead, job);
            response = run_file(
                &mut call,
                &mut run,
                lane,
                PhaseTrace::new(Instant::now()),
                rx,
                preview,
                &mut completion,
            )
            .await;
        }
        if response.data["code"] == edit_approval::STALE_APPROVAL {
            completion = None;
            response = Response::error(
                &run.request_id,
                "files_changed",
                "The files kept changing while the question was open, so nothing was changed. Try again.",
            );
        }
        if !claim_active_tool_call(&call.active, call.route, call.corr) {
            call.metrics
                .step_order
                .stopped_after_handoff(call.route, call.corr);
            return;
        }
        let (mut text, repeat_text) = completion.map_or_else(
            || {
                (
                    crate::subc_format::format_response_with_context(
                        &run.bare_name,
                        &response,
                        &run.format_context,
                    ),
                    None,
                )
            },
            |completion| (completion.text, completion.repeat_text),
        );
        let partial_delete = response.data["deleted"]
            .as_array()
            .is_some_and(|paths| !paths.is_empty());
        let refused = !response.success
            && !partial_delete
            && (repeat_text.is_none()
                || crate::access_policy::closes_path(&response)
                || response.data["code"] == "permission_denied");
        if let (Some(repeat), Some(ctx)) = (
            run.repeat(refused),
            call.executor.actor_context(&run.identity.root),
        ) {
            if let Some(stable) = repeat_text.as_deref() {
                repeat.observe_final_reply(&ctx, &mut response, stable, &mut text);
            } else {
                repeat.observe(&ctx, &mut response, &mut text);
            }
        }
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
    completion: &mut Option<ToolCallCompletion>,
) -> Response {
    let operation = if run.bare_name == "read" {
        "read"
    } else {
        "write"
    };
    let mut response = await_executor_response(first, run.request_id.clone()).await;
    let mut preview = first_preview.await.ok();
    let mut grants = Vec::new();
    let mut arguments_asked = false;
    if consent::requested_ask(&response).is_some()
        && (matches!(run.bare_name.as_str(), "grep" | "glob" | "search")
            || (response.data[ASK_RULES_ONLY] != true
                && matches!(run.identity.harness.as_str(), "opencode" | "opencode2")
                && matches!(run.bare_name.as_str(), "move" | "ast_replace")))
    {
        let Some(first) = preview.take() else {
            return unavailable(&run.request_id);
        };
        for question in first.questions {
            let subject = question.patterns.join(", ");
            let started = Instant::now();
            let operation = question.permission;
            if !call.ask(question, false).await {
                return declined(&run.request_id, operation, &subject);
            }
            call.extend_deadline(started.elapsed());
        }
        arguments_asked = true;
    }
    if run.bare_name == "read"
        && matches!(run.identity.harness.as_str(), "opencode" | "opencode2")
        && response.data[ASK_RULES_ONLY] != true
    {
        if let Some(grant) = consent::requested_ask(&response) {
            let written = ask_as_written(&response, &grant);
            let started = Instant::now();
            if !call
                .ask(
                    file_question(
                        &run.identity.project_root,
                        run.identity.root.as_path(),
                        written,
                        &grant.path,
                        None,
                    ),
                    false,
                )
                .await
            {
                return declined(&run.request_id, "read", &grant.path.to_string_lossy());
            }
            call.extend_deadline(started.elapsed());
            arguments_asked = true;
        }
    }
    while consent::requested_ask(&response).is_some() {
        call.pending_again();
        if let Err(error) = accept_outside(call, run, &response, &mut grants, arguments_asked).await
        {
            return error;
        }
        let (job, observed) = prepare(run, grants.clone());
        response = await_executor_response(
            call.resubmit(run, Lane::PureRead, job),
            run.request_id.clone(),
        )
        .await;
        preview = observed.await.ok();
    }
    if !response.success {
        return if consent::requested_ask(&response).is_some() {
            unavailable(&run.request_id)
        } else {
            response
        };
    }
    let Some(preview) = preview else {
        return unavailable(&run.request_id);
    };
    let checks_sources = matches!(run.identity.harness.as_str(), "opencode" | "opencode2")
        && matches!(run.bare_name.as_str(), "outline" | "zoom");
    let mut read_patterns = std::collections::HashSet::new();
    let has_filter = run
        .read_rules
        .as_ref()
        .is_some_and(|rules| rules.filter().is_some());
    let mut excluded = Vec::new();
    if preview.questions.is_empty() && !arguments_asked && !call.live() {
        return unavailable(&run.request_id);
    }
    let last = preview.questions.len().saturating_sub(1);
    for (index, question) in preview
        .questions
        .into_iter()
        .enumerate()
        .filter(|_| !arguments_asked)
    {
        let is_read = question.permission == "read";
        let subject = if is_read {
            question.patterns[0].clone()
        } else {
            question.patterns.join(", ")
        };
        let patterns = is_read.then(|| question.patterns.clone());
        let title = question.title;
        let started = Instant::now();
        let result = call
            .answer(question, index == last && !checks_sources)
            .await;
        if checks_sources && is_read && result == Answer::DeniedByRule && last > 0 {
            let path = run.identity.project_root.join(&subject);
            if let Some(rules) = run
                .read_rules
                .as_ref()
                .and_then(personal_read_rules::CallRules::filter)
            {
                use aft_base::read_rules::Effect;
                rules.note(
                    &path,
                    if rules.effect(&path) == Effect::Ask {
                        Effect::Ask
                    } else {
                        Effect::Deny
                    },
                );
            }
            excluded.push(path.to_string_lossy().into_owned());
            call.extend_deadline(started.elapsed());
            continue;
        }
        if result != Answer::Allowed {
            if call.identity.harness == "pi" {
                let message = match title {
                    Some("Publish GitHub comment?") => {
                        Some("Permission denied: GitHub comment was not published.")
                    }
                    Some("Edit GitHub comment?") => {
                        Some("Permission denied: GitHub comment was not edited.")
                    }
                    _ => None,
                };
                if let Some(message) = message {
                    return Response::error(&run.request_id, "permission_denied", message);
                }
            }
            return if has_filter && is_read {
                personal_read_rules::declined(&run.request_id)
            } else {
                declined(&run.request_id, operation, &subject)
            };
        }
        if checks_sources && is_read {
            read_patterns.insert(subject.clone());
        }
        if is_read {
            if let Some(personal_read_rules::CallRules::Known(rules)) = &mut run.read_rules {
                for pattern in patterns.into_iter().flatten() {
                    rules.allow(run.identity.project_root.join(pattern));
                }
            }
        }
        call.extend_deadline(started.elapsed());
    }
    let mut phase = phase;
    if let Some(wait) = call.metrics.step_order.wait_for_personal_reader(
        call.route,
        call.corr,
        call.permission_wait,
    ) {
        let started = Instant::now();
        let ready = tokio::select! {
            biased;
            result = wait => result.is_ok(),
            _ = call.connection.cancelled() => false,
            _ = call.drain.begun() => false,
        };
        if !ready {
            return unavailable(&run.request_id);
        }
        phase.note_step_wait(started.elapsed());
    }
    let mut read_round = 0;
    loop {
        run.reply_deadline = call.request.deadline.map_or_else(
            || Instant::now() + Duration::from_secs(60),
            |deadline| deadline.at(),
        );
        run.io_budget =
            tool_dispatch::tool_call_io_budget(tool_dispatch::plain_run_io_budget(call.corr));
        let (done, details) = oneshot::channel();
        let mut render = run.clone();
        if checks_sources && has_filter {
            // Until the source questions are answered this render is private.
            render.progress = None;
        }
        if !excluded.is_empty() {
            render.arguments["_exclude_read_paths"] = json!(excluded);
        }
        let ask_route = AskRoute::Elicitation {
            once: grants.clone(),
        };
        let deferred = deferred::Run::for_call(call, &render);
        let (job, pending) = if let Some(deferred) = &deferred {
            let (job, pending) = deferred.job(&render, ask_route, phase);
            (job, Some(pending))
        } else {
            (render.job(ask_route, phase, done), None)
        };
        let baseline = preview.baseline.clone();
        let job = with_observed_approval(job, baseline);
        let job = if excluded.is_empty() {
            job
        } else {
            Box::new(move |ctx: &AppContext| {
                crate::commands::with_host_read_exclusions(|| job(ctx))
            })
        };
        let mut response =
            await_executor_response(call.resubmit(run, lane, job), run.request_id.clone()).await;
        let mut rendered = None;
        if let (Some(deferred), Some(pending)) = (deferred, pending) {
            (response, rendered) = deferred.finish(call, &render, response, pending).await;
        } else if consent::requested_ask(&response).is_none() {
            rendered = details.await.ok();
        }
        if consent::requested_ask(&response).is_none() {
            if checks_sources && response.success {
                read_round += 1;
                let before = excluded.len();
                if let Err(error) =
                    check_rendered_sources(call, run, &response, &mut read_patterns, &mut excluded)
                        .await
                {
                    return error;
                }
                if excluded.len() > before {
                    if read_round == 8 {
                        let (tool, hint) = if run.bare_name == "outline" {
                            ("Outline", "target to a subdirectory")
                        } else {
                            ("Zoom", "batch")
                        };
                        return Response::error(&run.request_id, "permission_denied", format!("{tool} read authorization limit reached after 8 renders; narrow the {hint}."));
                    }
                    phase = PhaseTrace::new(Instant::now());
                    continue;
                }
            }
            *completion = rendered;
            if checks_sources && !has_filter && run.bare_name == "outline" && !excluded.is_empty() {
                if let Some(completion) = completion {
                    let note = format!("\n{} files left out by read rules.", excluded.len());
                    completion.text.push_str(&note);
                    if let Some(stable) = &mut completion.repeat_text {
                        stable.push_str(&note);
                    }
                }
            }
            return response;
        }
        call.pending_again();
        if let Err(error) = accept_outside(call, run, &response, &mut grants, true).await {
            return error;
        }
        phase = PhaseTrace::new(Instant::now());
    }
}

/// A symlink or re-export can make a result include a file the call never
/// named. Keep the rendered text private until the host checks every source.
async fn check_rendered_sources(
    call: &mut Call,
    run: &PlainToolRun,
    response: &Response,
    allowed: &mut std::collections::HashSet<String>,
    excluded: &mut Vec<String>,
) -> Result<(), Response> {
    let manifest = &response.data["content_files"];
    if run.bare_name == "outline"
        && manifest.is_null()
        && run.arguments["target"]
            .as_str()
            .is_some_and(|target| questions::resource_read(target).is_some())
    {
        return Ok(());
    }
    let missing = || {
        Response::error(
            &run.request_id,
            "permission_denied",
            "The tool did not provide its source files for read authorization.",
        )
    };
    let files = manifest.as_array().ok_or_else(missing)?;
    let rule_filter = run
        .read_rules
        .as_ref()
        .and_then(personal_read_rules::CallRules::filter);
    let mut distinct = std::collections::HashSet::new();
    let mut denied = 0;
    for file in files {
        let file = file
            .as_str()
            .filter(|path| !path.is_empty())
            .ok_or_else(missing)?;
        if !distinct.insert(file) {
            continue;
        }
        if excluded.iter().any(|path| path == file) {
            return Err(Response::error(
                &run.request_id,
                "permission_denied",
                "The tool did not exclude a read-denied file.",
            ));
        }
        let path = Path::new(file);
        let question = file_question(
            &run.identity.project_root,
            run.identity.root.as_path(),
            path,
            path,
            None,
        );
        let pattern = question.patterns[0].clone();
        if allowed.contains(&pattern) {
            continue;
        }
        if let Some(rules) = rule_filter {
            use aft_base::read_rules::Effect;
            match rules.effect(Path::new(file)) {
                Effect::Allow => continue,
                Effect::Ask => {}
                Effect::Deny => return Err(personal_read_rules::declined(&run.request_id)),
            }
        }
        call.pending_again();
        let started = Instant::now();
        match call.answer(question, false).await {
            Answer::Allowed => {
                allowed.insert(pattern);
            }
            Answer::DeniedByRule => {
                denied += 1;
                excluded.push(file.to_owned());
                if let Some(rules) = rule_filter {
                    rules.note(Path::new(file), aft_base::read_rules::Effect::Ask);
                }
            }
            Answer::Refused => {
                return Err(if rule_filter.is_some() {
                    personal_read_rules::declined(&run.request_id)
                } else {
                    declined(&run.request_id, "read", file)
                })
            }
        }
        call.extend_deadline(started.elapsed());
    }
    if run.bare_name == "outline" && denied > 0 && denied == distinct.len() {
        return Err(declined(&run.request_id, "read", "all source files"));
    }
    Ok(())
}

fn with_observed_approval(
    job: crate::context::ExecutorJob,
    baseline: Option<Baseline>,
) -> crate::context::ExecutorJob {
    Box::new(move |ctx: &AppContext| {
        if let Some(baseline) = baseline {
            edit_approval::approved(baseline, || job(ctx))
        } else {
            job(ctx)
        }
    })
}

async fn accept_outside(
    call: &mut Call,
    run: &PlainToolRun,
    response: &Response,
    grants: &mut Vec<AccessGrant>,
    final_question: bool,
) -> Result<(), Response> {
    let grant = consent::requested_ask(response).ok_or_else(|| unavailable(&run.request_id))?;
    // Bound the number of grants and stop when the engine repeats one the
    // host already granted, rather than asking the same question indefinitely.
    if grants.len() >= 256 || grants.contains(&grant) || !call.live() {
        return Err(unavailable(&run.request_id));
    }
    let written = ask_as_written(response, &grant).to_path_buf();
    let for_host = grant.clone();
    let harness = run.identity.harness.clone();
    let rules_only = response.data[ASK_RULES_ONLY] == true;
    let external_search =
        run.bare_name == "search" && matches!(harness.as_str(), "opencode" | "opencode2");
    let questions = tokio::task::spawn_blocking(move || {
        let mut questions = Vec::new();
        if external_search {
            questions.push(questions::external_search(&for_host, rules_only));
        }
        if !external_search || !rules_only {
            questions.push(outside_question(&for_host, &written, &harness, rules_only));
        }
        questions
    })
    .await
    .map_err(|_| unavailable(&run.request_id))?;
    let last = questions.len() - 1;
    for (index, question) in questions.into_iter().enumerate() {
        let started = Instant::now();
        if !call.ask(question, final_question && index == last).await {
            if run.identity.harness == "pi" {
                return Err(Response::error(
                    &run.request_id,
                    "permission_denied",
                    "Permission denied: outside access was denied.",
                ));
            }
            let operation = match grant.operation {
                AccessOperation::Read => "read",
                AccessOperation::Write => "write",
            };
            return Err(declined(
                &run.request_id,
                operation,
                &grant.path.to_string_lossy(),
            ));
        }
        call.extend_deadline(started.elapsed());
    }
    if !final_question && !call.live() {
        return Err(unavailable(&run.request_id));
    }
    grants.push(grant);
    Ok(())
}

fn ask_as_written<'a>(response: &'a Response, grant: &'a AccessGrant) -> &'a Path {
    response.data["ask_as_written"]
        .as_str()
        .map(Path::new)
        .unwrap_or(&grant.path)
}

fn checked_read_location(written: &Path, fallback: PathBuf) -> PathBuf {
    aft_base::call_places::current()
        .and_then(|places| places.checked_location(written))
        .unwrap_or(fallback)
}
