use crate::bash_background::output::RUNNING_OUTPUT_PREVIEW_BYTES;

pub(crate) mod capture;
use crate::bash_background::persistence::BgMode;
use crate::bash_background::registry::{BgTaskSnapshot, ExtendHardKillError};
use crate::context::AppContext;
use crate::protocol::{BgTaskStatus, RawRequest, Response};
use base64::Engine;
use serde::Deserialize;
use serde_json::json;
use std::num::NonZeroU64;

const PREVIEW_BYTES: usize = RUNNING_OUTPUT_PREVIEW_BYTES;
// Reserve the same delivery space as list bodies for page headers, task
// status and reminders. Stdout and stderr pages share this budget in a reply.
const STATUS_PAGE_TEXT_BYTES: usize = crate::tool_output::LIST_BODY_BYTES;

/// Guidance for the `bash` call paths (foreground wait, promotion) whose own
/// task disappeared. Tools that take a task id from the agent use the shorter
/// one-line replies below instead.
pub(crate) const UNKNOWN_TASK_GUIDANCE: &str = "No record of this task exists for this session. If this ID came from a bash tool result or completion notice, its record was lost (for example across an AFT restart); otherwise it is not a task ID. Either way, re-run the command instead of polling.";

/// Render the standard missing-task explanation for status and handoff replies.
pub fn format_unknown_task_message(task_id: &str) -> String {
    format!("background task not found: {task_id}. {UNKNOWN_TASK_GUIDANCE}")
}

/// One-line reply when `bash_status`, `bash_kill` or `bash_watch` is given a
/// task id this session does not know. The id may be made up, or the task's
/// record may have been lost (for example across an AFT restart); either way
/// the useful next step is to run the command with the command tool, named
/// here as the host serves it (`shell_tool`). The `background task not found:`
/// prefix stays so callers that match on it keep working.
pub(crate) fn format_unknown_polled_task_message(task_id: &str, shell_tool: &str) -> String {
    let hint = aft_base::tool_gate::reply_tool_available("bash")
        .then(|| format!(" To run a command, use `{shell_tool}`."))
        .unwrap_or_default();
    format!("background task not found: {task_id}. This session has no record of it (a record can be lost across an AFT restart).{hint}")
}

/// One-line reply when `bash_write` is given a task id this session does not
/// know. Agents sometimes call `bash_write` as if it were the shell, with
/// invented ids, so the reply sends them to the command tool (`shell_tool`,
/// the host's served name for it) instead of explaining lost records.
pub(crate) fn format_unknown_write_task_message(task_id: &str, shell_tool: &str) -> String {
    if aft_base::tool_gate::reply_tool_available("bash") {
        format!("background task not found: {task_id}. To run a command, use `{shell_tool}`; `bash_write` only types into a task that `{shell_tool}` started.")
    } else {
        format!("background task not found: {task_id}.")
    }
}

pub(crate) fn format_erased_task_message(task_id: &str) -> String {
    format!(
        "background task row was erased: {task_id}. A recently armed watch still references this task; stop polling this ID and treat the missing row as a terminal storage failure."
    )
}

#[derive(Debug, Deserialize)]
struct BashStatusParams {
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    output_mode: Option<String>,
    /// Raw transport cursor: pages contain at most 64 KiB. output_next_offset
    /// advances by bytes actually returned; output_has_more reports whether
    /// more captured bytes remain past that offset. PTY byte paging omits
    /// full-history screen replay; request a screen separately without offsets.
    #[serde(default)]
    output_offset: Option<u64>,
    /// The stderr page has independent stderr_next_offset/stderr_has_more fields.
    #[serde(default)]
    stderr_offset: Option<u64>,
    #[serde(default)]
    extend_timeout: Option<NonZeroU64>,
    /// Also return a finished task's structured result (see
    /// `bash_orchestrate::attach_structured_output`).
    #[serde(default)]
    structured_output: bool,
}

pub fn handle(req: &RawRequest, ctx: &AppContext) -> Response {
    handle_with_observation_only(req, ctx, false)
}

/// `observation_only` is transport-owned, never read from tool arguments.
pub fn handle_with_observation_only(
    req: &RawRequest,
    ctx: &AppContext,
    observation_only: bool,
) -> Response {
    handle_with_task_scopes(req, ctx, observation_only, &[None])
}

/// Only the transport supplies the authenticated task lifetime scopes.
pub fn handle_with_task_scopes(
    req: &RawRequest,
    ctx: &AppContext,
    observation_only: bool,
    scopes: &[Option<&subc_protocol::scope::ScopeStamp>],
) -> Response {
    handle_projected(req, ctx, observation_only, scopes, false)
}

/// Internal byte transport for the app's shell pane, not an agent reply.
pub fn handle_shell_pane_output(req: &RawRequest, ctx: &AppContext) -> Response {
    handle_projected(req, ctx, true, &[None], true)
}

fn handle_projected(
    req: &RawRequest,
    ctx: &AppContext,
    observation_only: bool,
    scopes: &[Option<&subc_protocol::scope::ScopeStamp>],
    shell_pane: bool,
) -> Response {
    let raw_params = req
        .params
        .get("params")
        .cloned()
        .unwrap_or_else(|| req.params.clone());
    let params = match serde_json::from_value::<BashStatusParams>(raw_params) {
        Ok(params) => params,
        Err(e) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("bash_status: invalid params: {e}"),
            );
        }
    };

    let output_mode = params.output_mode.clone();
    let output_offset = params.output_offset;
    let stderr_offset = params.stderr_offset;
    let structured_output = params.structured_output;
    let Some(task_id) = params.task_id else {
        return Response::error(&req.id, "invalid_request", "bash_status: missing task_id");
    };
    let extend_timeout = params.extend_timeout;
    if observation_only && extend_timeout.is_some() {
        return Response::error(
            &req.id,
            "timeout_extension_refused",
            "Cannot extend a timeout from a read-only status call.",
        );
    }
    let timeout_scopes = extend_timeout.map(|_| {
        scopes
            .iter()
            .map(|scope| scope.map(crate::db::access_grants::ScopeKey::from_stamp))
            .collect::<Vec<_>>()
    });

    if let Some(output_mode) = output_mode.as_deref() {
        if !matches!(output_mode, "screen" | "raw" | "both") {
            return Response::error(
                &req.id,
                "invalid_request",
                "bash_status: output_mode must be one of screen, raw, or both",
            );
        }
    }

    let storage_dir = crate::bash_background::task_storage_dir(ctx);
    let task_id =
        ctx.bash_background()
            .resolve_task_reference(&task_id, req.session(), &storage_dir);
    let config = ctx.config();
    let project_root = config.project_root.as_deref();
    let store_unavailable = ctx.database_runtime_unavailable_reason();
    // A delegated worker reading a task's status is waiting on it (its
    // `bash_watch` polls this): keep the task's default hard kill at least one
    // worker wait limit away. See `BgTaskRegistry::renew_hard_kill`.
    if extend_timeout.is_none()
        && !observation_only
        && req.worker_session()
        && store_unavailable.is_none()
    {
        ctx.bash_background().renew_hard_kill(
            &task_id,
            req.session(),
            std::time::Duration::from_millis(
                crate::commands::bash_orchestrate::worker_wait_max_ms(ctx),
            ),
        );
    }
    let erased = if observation_only {
        ctx.bash_background()
            .observed_erased_watch_reference(&task_id)
    } else {
        ctx.bash_background().has_erased_watch_reference(&task_id)
    };
    if erased {
        return if observation_only {
            Response::error(&req.id, "task_not_found", "The viewed task was not found.")
        } else {
            Response::error(&req.id, "task_erased", format_erased_task_message(&task_id))
        };
    }
    // Settled: a kill in flight is waited out (bounded) so callers that stop
    // polling at the first non-running status see its terminal outcome.
    let mut disk_paths = None;
    let own_snapshot = if observation_only {
        ctx.bash_background()
            .observation_status(
                &task_id,
                req.session(),
                project_root,
                &storage_dir,
                PREVIEW_BYTES,
            )
            .map(|(snapshot, paths)| {
                disk_paths = Some(paths);
                snapshot
            })
    } else if store_unavailable.is_some() {
        ctx.bash_background()
            .terminal_status_from_disk(&task_id, req.session(), project_root, &storage_dir)
            .map(|(snapshot, paths)| {
                disk_paths = Some(paths);
                snapshot
            })
    } else {
        ctx.bash_background().status_settled_owned(
            &task_id,
            req.session(),
            project_root,
            &storage_dir,
            PREVIEW_BYTES,
        )
    };
    let mut worker_owner = None;
    let snapshot = own_snapshot
        .map(|snapshot| (snapshot, true))
        .or_else(|| {
            // An observation-only read is restricted to the request's session;
            // ordinary reads may also resolve a delegated worker's task.
            if observation_only || extend_timeout.is_some() {
                return None;
            }
            worker_owner = ctx
                .bash_background()
                .readable_worker_task_owner(&task_id, &storage_dir);
            let owner = worker_owner.as_deref()?;
            if observation_only {
                ctx.bash_background()
                    .observation_status(&task_id, owner, None, &storage_dir, PREVIEW_BYTES)
                    .map(|(snapshot, paths)| {
                        disk_paths = Some(paths);
                        snapshot
                    })
            } else if store_unavailable.is_some() {
                ctx.bash_background()
                    .terminal_status_from_disk(&task_id, owner, None, &storage_dir)
                    .map(|(snapshot, paths)| {
                        disk_paths = Some(paths);
                        snapshot
                    })
            } else {
                ctx.bash_background().status_settled_owned(
                    &task_id,
                    owner,
                    None,
                    &storage_dir,
                    PREVIEW_BYTES,
                )
            }
            .map(|snapshot| (snapshot, owner == req.session()))
        })
        .or_else(|| {
            // Standalone unstamped tasks retain their existing same-project fallback.
            // Scoped calls must not search other sessions after an exact miss.
            if !observation_only
                && extend_timeout.is_none()
                && crate::access_policy::current_scope().is_none()
                && store_unavailable.is_none()
            {
                ctx.bash_background()
                    .status_settled(
                        &task_id,
                        req.session(),
                        project_root,
                        Some(&storage_dir),
                        PREVIEW_BYTES,
                    )
                    .map(|snapshot| (snapshot, false))
            } else {
                None
            }
        });
    let task_session = worker_owner.as_deref().unwrap_or(req.session());
    match snapshot {
        Some((mut snapshot, same_session)) => {
            if let Some(scopes) = &timeout_scopes {
                if ctx.bash_background().task_is_outside_timeout_scopes(
                    &task_id,
                    req.session(),
                    scopes,
                ) {
                    return timeout_extension_error(req, &task_id, ExtendHardKillError::NotFound);
                }
                if snapshot.info.status.is_terminal() {
                    return timeout_extension_error(req, &task_id, ExtendHardKillError::NotRunning);
                }
            }
            append_ending_notices(&mut snapshot);
            let inputs_captured = snapshot.remote_inputs_captured;
            let inputs_copied = snapshot.remote_inputs_copied;
            // The capture warning asks the caller to wait for acceptance, so it
            // is added only while the task is not terminal; a terminal task's
            // reply is returned without it.
            let in_flight = !snapshot.info.status.is_terminal();
            let running_raw = if snapshot.info.mode == BgMode::Pipes
                && snapshot.info.status == BgTaskStatus::Running
                && output_mode.as_deref() == Some("raw")
                && output_offset.is_none()
                && stderr_offset.is_none()
                && !(inputs_captured == Some(false)
                    && matches!(snapshot.phase, None | Some("submitting")))
            {
                Some(std::mem::take(&mut snapshot.output_preview))
            } else {
                None
            };
            // A byte-paged read returns only its page below. Rendering the PTY
            // screen would replay the whole PTY log on every page, so the
            // screen is skipped; unless raw-only output was asked for, a note
            // in its place says how to request the screen.
            let pty_raw = if output_offset.is_some() {
                if snapshot.info.mode == BgMode::Pty
                    && !matches!(output_mode.as_deref(), Some("raw"))
                {
                    snapshot.pty_screen = Some("[PTY screen omitted while paging raw bytes; request screen mode without output_offset.]".into());
                }
                None
            } else {
                maybe_render_pty_screen(
                    ctx,
                    task_session,
                    &task_id,
                    &mut snapshot,
                    output_mode.as_deref(),
                    disk_paths.as_ref(),
                )
            };
            if snapshot.info.mode == BgMode::Pty && snapshot.info.status.is_terminal() {
                ctx.bash_background()
                    .append_db_hint(&task_id, &mut snapshot.output_preview);
            }
            let mut response = if let Some(refusal) = &snapshot.remote_refusal {
                if extend_timeout.is_some() {
                    return timeout_extension_error(req, &task_id, ExtendHardKillError::Remote);
                }
                let extra = refusal.reply_data(json!(snapshot));
                Response::error_with_data(&req.id, refusal.code, &refusal.message, extra)
            } else if snapshot.sandbox_native
                && snapshot.sandbox_unavailable
                && snapshot.exit_code
                    == Some(i64::from(
                        crate::sandbox_spawn::SANDBOX_UNAVAILABLE_EXIT_CODE,
                    ))
            {
                Response::error_with_data(
                    &req.id,
                    "sandbox_unavailable",
                    &crate::sandbox_spawn::start_failure::message(
                        &snapshot.output_preview,
                        ctx.is_daemon_mode(),
                    ),
                    json!({
                        "task_id": snapshot.info.task_id,
                        "exit_code": snapshot.exit_code,
                        "output_preview": snapshot.output_preview,
                    }),
                )
            } else {
                let mode = snapshot.info.mode.clone();
                let page_text_budget = if mode == BgMode::Pipes
                    && output_offset.is_some()
                    && stderr_offset.is_some()
                {
                    STATUS_PAGE_TEXT_BYTES / 2
                } else {
                    STATUS_PAGE_TEXT_BYTES
                };
                let mut data = json!(snapshot);
                if let Some(preview) = running_raw {
                    data["running_output_preview"] = json!(preview);
                }
                let mut pages = capture::Pages::new(&task_id, task_session, disk_paths.as_ref());
                if let Some(warning) = snapshot.timeout_cleanup_warning() {
                    data["timeout_cleanup_warning"] = json!(warning);
                }
                if let Some(reason) = &store_unavailable {
                    data["store_unavailable"] = json!(reason);
                    data["output_preview"] = json!(format!(
                        "[Store unavailable: {reason}; status and output read from the task bundle]\n{}",
                        data["output_preview"].as_str().unwrap_or_default(),
                    ));
                }
                if matches!(output_mode.as_deref(), Some("raw" | "both")) {
                    if let Some((text, omitted)) = pty_raw {
                        data["pty_raw"] = json!(text);
                        if omitted > 0 {
                            data["pty_raw_omitted_bytes"] = json!(omitted);
                        }
                    }
                }
                if let Some(offset) = output_offset {
                    let artifact = if mode == BgMode::Pty {
                        crate::bash_background::persistence::TaskArtifact::Pty
                    } else {
                        crate::bash_background::persistence::TaskArtifact::Stdout
                    };
                    match read_status_artifact_page(
                        ctx,
                        &mut pages,
                        artifact,
                        offset,
                        page_text_budget,
                        shell_pane,
                    ) {
                        Ok((page, text, content)) => {
                            data["output_page_text"] = json!(text);
                            if mode == BgMode::Pty
                                && matches!(output_mode.as_deref(), Some("raw" | "both"))
                            {
                                data["pty_raw"] = json!(&content);
                            }
                            let bytes = if shell_pane {
                                &page.bytes
                            } else {
                                content.as_bytes()
                            };
                            data["output_chunk_base64"] =
                                json!(base64::engine::general_purpose::STANDARD.encode(bytes));
                            data["output_next_offset"] = json!(page.next_offset);
                            data["output_has_more"] = json!(page.has_more);
                            if page.removed_prefix > 0 {
                                data["output_removed_bytes"] = json!(page.removed_prefix);
                            }
                        }
                        Err(error) => {
                            return Response::error(
                                &req.id,
                                "artifact_refused",
                                format!("bash_status: task output refused: {error}"),
                            );
                        }
                    }
                }
                if mode == BgMode::Pipes {
                    if let Some(offset) = stderr_offset {
                        match read_status_artifact_page(
                            ctx,
                            &mut pages,
                            crate::bash_background::persistence::TaskArtifact::Stderr,
                            offset,
                            page_text_budget,
                            shell_pane,
                        ) {
                            Ok((page, text, content)) => {
                                data["stderr_page_text"] = json!(text);
                                let bytes = if shell_pane {
                                    &page.bytes
                                } else {
                                    content.as_bytes()
                                };
                                data["stderr_chunk_base64"] =
                                    json!(base64::engine::general_purpose::STANDARD.encode(bytes));
                                data["stderr_next_offset"] = json!(page.next_offset);
                                data["stderr_has_more"] = json!(page.has_more);
                                if page.removed_prefix > 0 {
                                    data["stderr_removed_bytes"] = json!(page.removed_prefix);
                                }
                            }
                            Err(error) => {
                                return Response::error(
                                    &req.id,
                                    "artifact_refused",
                                    format!("bash_status: task stderr refused: {error}"),
                                );
                            }
                        }
                    }
                }
                if let (Some(extra), Some(scopes)) = (extend_timeout, timeout_scopes.as_deref()) {
                    let result = ctx.bash_background().extend_hard_kill(
                        &task_id,
                        req.session(),
                        extra,
                        scopes,
                    );
                    let total = match result {
                        Ok(limit) => crate::shell_format::format_wait_limit(limit),
                        Err(error) => return timeout_extension_error(req, &task_id, error),
                    };
                    data["timeout_extension"] = json!(format!(
                        "Timeout extended: the task stops at {total} after launch if it is still running."
                    ));
                }
                if snapshot.bash_output_list_envelope.is_some()
                    && (data["output_page_text"].is_string()
                        || data["stderr_page_text"].is_string())
                {
                    // The compressed preview counts lines from the whole task;
                    // a page reports its own raw-byte range and continuation.
                    let data = data.as_object_mut().expect("status snapshot is an object");
                    data.remove("bash_output_list_envelope");
                    data.remove("output_preview");
                    data.remove("output_truncated");
                }
                if in_flight && !observation_only {
                    let line = ctx
                        .bash_background()
                        .take_folder_wait_line(&task_id, task_session);
                    if let Some(line) = line {
                        data["folder_wait_note"] = json!(line);
                    }
                }
                if in_flight {
                    if let Some(wait) = ctx
                        .bash_background()
                        .program_door_wait(&task_id, task_session)
                    {
                        data["program_door_wait_note"] = json!(wait.line);
                    }
                } else if let Some(note) = snapshot.program_door_result_note.as_deref() {
                    data["program_door_result_note"] = json!(note);
                }
                pages.finish(&mut snapshot, same_session);
                let mut response = Response::success(&req.id, data);
                if structured_output && !in_flight {
                    super::bash_orchestrate::attach_structured_output(
                        ctx,
                        &mut response,
                        &task_id,
                        task_session,
                    );
                }
                response
            };
            response.notices.settings_protection = snapshot.settings_protection_notice;
            response.notices.masked_shell_command =
                snapshot.display_command.map(String::into_boxed_str);
            if inputs_captured == Some(false) && in_flight {
                let mut response =
                    super::bash_orchestrate::with_input_advice(&response, inputs_copied);
                // A running task's text leaves out the preview that holds the
                // advice, and a job counts as running before it is accepted.
                response.data["remote_input_advice"] =
                    json!(super::bash_orchestrate::remote_input_advice(inputs_copied));
                response
            } else {
                response
            }
        }
        None => {
            if observation_only {
                return Response::error(
                    &req.id,
                    "task_not_found",
                    "The viewed task was not found.",
                );
            }
            // Replay records a refusal before returning no snapshot. Consult
            // both supported layouts so this task names the reader mismatch
            // rather than pretending its record was lost.
            let session_dir =
                crate::bash_background::persistence::session_tasks_dir(&storage_dir, req.session());
            if crate::bash_background::persistence::validate_task_id(&task_id).is_ok() {
                for path in [
                    session_dir
                        .join(&task_id)
                        .join("control")
                        .join("metadata.json"),
                    session_dir.join(format!("{task_id}.json")),
                ] {
                    if let Some(refusal) = crate::persisted_format::refusal_covering(
                        crate::persisted_format::PersistedStore::BashTask,
                        &path,
                    ) {
                        return Response::error(
                            &req.id,
                            crate::persisted_format::CODE,
                            refusal.to_string(),
                        );
                    }
                }
            }
            if ctx.app().database_unusable().is_some() {
                return Response::error(
                    &req.id,
                    "database_unavailable",
                    format!(
                        "No finished record of {task_id} can be read. {}",
                        crate::db::damage::REFUSAL
                    ),
                );
            }
            if let Some(reason) = &store_unavailable {
                return Response::error(&req.id, "database_unavailable", format!(
                    "Store unavailable: {reason}; no readable finished task bundle for {task_id}. Running tasks require the store to recover.",
                ));
            }
            let unadopted = ctx.config().project_root.as_deref().and_then(|root| {
                ctx.bash_background()
                    .unadopted_task_message(&task_id, req.session(), root)
            });
            match unadopted {
                Some(message) => Response::error(&req.id, "task_not_adopted", message),
                None => Response::error(
                    &req.id,
                    "task_not_found",
                    format_unknown_polled_task_message(&task_id, req.host_tool_names().shell()),
                ),
            }
        }
    }
}

/// AFT's own lines about how the command ended, below its output and above the
/// list trailer.
pub(crate) fn append_ending_notices(
    snapshot: &mut crate::bash_background::registry::BgTaskSnapshot,
) {
    let trailer = snapshot
        .bash_output_list_envelope
        .as_ref()
        .map(crate::list_surfaces::bash::envelope_trailer);
    if let Some(note) = snapshot.approval_ending_note() {
        crate::local_secret::refusal::append_ending_line(
            &mut snapshot.output_preview,
            note,
            trailer.as_deref(),
        );
    }
    if let Some(refusal) = &snapshot.sudo_refusal {
        refusal.append_notice(&mut snapshot.output_preview, trailer.as_deref());
    }
    crate::bash_background::sandbox_refusal::append_notices(
        &mut snapshot.output_preview,
        snapshot.app_launch_blocked,
        snapshot.escape_advice,
        snapshot.missed_login.as_ref(),
        snapshot.saved_key_write_refused,
        snapshot.macos_exec_refusal,
        snapshot.windows_change_refusal.as_ref(),
        snapshot.windows_msys_refusal,
        snapshot.linux_namespace_refusal.as_ref(),
        snapshot.secret_restart_notice_at,
        trailer.as_deref(),
    );
}

fn timeout_extension_error(
    req: &RawRequest,
    task_id: &str,
    error: ExtendHardKillError,
) -> Response {
    let message = match error {
        ExtendHardKillError::NotFound => {
            return Response::error(
                &req.id,
                "task_not_found",
                format_unknown_polled_task_message(task_id, req.host_tool_names().shell()),
            );
        }
        ExtendHardKillError::NotRunning => {
            "Cannot extend the timeout: the task is no longer running."
        }
        ExtendHardKillError::Remote => "A build-server job's time limit can't be changed. It counts from the job's start; waiting for a free server doesn't use it up.",
        ExtendHardKillError::TooLarge => "Cannot extend the timeout: the new limit is too large.",
        ExtendHardKillError::SaveFailed => {
            "Could not save the new timeout. The limit did not change."
        }
    };
    Response::error(&req.id, "timeout_extension_refused", message)
}

fn maybe_render_pty_screen(
    ctx: &AppContext,
    session_id: &str,
    task_id: &str,
    snapshot: &mut BgTaskSnapshot,
    output_mode: Option<&str>,
    disk_paths: Option<&crate::bash_background::persistence::TaskPaths>,
) -> Option<(String, u64)> {
    if snapshot.info.mode != BgMode::Pty {
        return None;
    }
    let (mut capture, key) = match disk_paths {
        Some(paths) => match crate::bash_background::capture_cut::sample_with_cut(
            paths,
            crate::bash_background::persistence::TaskArtifact::Pty,
        ) {
            Ok((file, _, removed)) => (
                pty_view::PtyCapture::Disk(file, removed),
                format!("file:{}", paths.pty.display()),
            ),
            Err(error) => {
                snapshot.pty_screen = Some(pty_screen_unavailable(&error.to_string()));
                return None;
            }
        },
        None => (
            pty_view::PtyCapture::Registry {
                ctx,
                task_id,
                session_id,
            },
            format!("task:{session_id}/{task_id}"),
        ),
    };
    let registry = ctx.bash_background();
    let project_raw = |tail: &pty_view::RawTail| {
        registry
            .masked_status_page_with_display(
                task_id,
                crate::bash_background::persistence::TaskArtifact::Pty,
                (tail.omitted, &tail.bytes),
                Some((session_id, disk_paths)),
                false,
                None,
            )
            .0
    };
    if !matches!(output_mode, Some("raw")) {
        let rows = snapshot.pty_rows.unwrap_or(24);
        let cols = snapshot.pty_cols.unwrap_or(80);
        match pty_view::render_screen(
            &key,
            &mut capture,
            rows,
            cols,
            |screen, rows, cols| {
                registry.agent_pty_screen(task_id, session_id, disk_paths, screen, rows, cols)
            },
            project_raw,
        ) {
            Ok(screen) => snapshot.pty_screen = Some(screen),
            Err(error) => {
                snapshot.pty_screen = Some(pty_screen_unavailable(&error));
                return None;
            }
        }
    }
    if !matches!(output_mode, Some("raw" | "both")) {
        return None;
    }
    match pty_view::raw_tail(&mut capture) {
        Ok(tail) => Some((tail.text(project_raw(&tail)), tail.omitted)),
        Err(error) => {
            snapshot.pty_screen = Some(pty_screen_unavailable(&error));
            None
        }
    }
}

fn pty_screen_unavailable(error: &str) -> String {
    format!("[PTY screen unavailable: failed to read raw output: {error}]")
}

#[path = "bash_status_pty.rs"]
mod pty_view;

fn read_status_artifact_page(
    ctx: &AppContext,
    pages: &mut capture::Pages<'_>,
    artifact: crate::bash_background::persistence::TaskArtifact,
    offset: u64,
    text_budget: usize,
    shell_pane: bool,
) -> Result<
    (
        crate::bash_background::registry::ArtifactPage,
        String,
        String,
    ),
    String,
> {
    let registry = ctx.bash_background();
    let read = |offset| {
        if let Some(paths) = pages.disk_paths {
            crate::bash_background::capture_cut::read_page_context_with(
                paths,
                artifact,
                offset,
                || {},
            )
            .map_err(|error| format!("artifact_refused: {error}"))
        } else {
            registry.read_artifact_page_context(pages.task, pages.session, artifact, offset)
        }
    };
    let mut sampled = read(offset)?;
    let start = sampled.page.next_offset - sampled.page.bytes.len() as u64;
    if sampled.page.removed_prefix > 0 && offset > start {
        // Only an offset from before the front was removed can lie past the
        // end. Continue at the same byte, or at the first one still there.
        sampled = read(offset.saturating_sub(sampled.page.removed_prefix))?;
    }
    let (mut page, mut source) = (sampled.page, sampled.source);
    let start = page.next_offset - page.bytes.len() as u64;
    // The line budget shrinks with the byte budget when two streams share a reply.
    let line_budget = crate::tool_output::LIST_BODY_LINES * text_budget / STATUS_PAGE_TEXT_BYTES;
    let line_end = memchr::memchr_iter(b'\n', &page.bytes)
        .nth(line_budget.saturating_sub(1))
        .map_or(page.bytes.len(), |newline| newline + 1);
    let mut end = status_page_endpoint(&page.bytes, text_budget.min(line_end));
    let (text, display, content) = loop {
        let (text, display, content) = if shell_pane {
            (
                String::from_utf8_lossy(&page.bytes[..end]).into_owned(),
                None,
                String::new(),
            )
        } else {
            pages.render(ctx, artifact, start, &page.bytes[..end], &mut source)
        };
        if text.len() <= text_budget && crate::tool_output::line_count(&text) <= line_budget {
            break (text, display, content);
        }
        // Lossy UTF-8 conversion and masking can expand the preview. Retry
        // with fewer source bytes rather than cutting text past its cursor.
        end = status_page_endpoint(&page.bytes, end / 2);
    };
    page.has_more |= end < page.bytes.len();
    page.next_offset = start + end as u64;
    page.bytes.truncate(end);
    pages.record(artifact, start, page.next_offset, display.as_deref());
    Ok((page, text, content))
}

fn status_page_endpoint(bytes: &[u8], limit: usize) -> usize {
    let end = limit.min(bytes.len());
    // The mask renderer widens ranges to a whole character. Leave that
    // character for the next page rather than showing it on both pages.
    for start in (end.saturating_sub(3)..end).rev() {
        let width = bytes[start].leading_ones() as usize;
        if (2..=4).contains(&width)
            && end < start + width
            && bytes
                .get(start..start + width)
                .is_some_and(|part| std::str::from_utf8(part).is_ok())
        {
            return start;
        }
    }
    aft_base::text_boundary::preserve_token_boundaries(bytes, 0..end, limit).end
}

#[cfg(test)]
mod tests {
    use super::{
        format_erased_task_message, format_unknown_polled_task_message,
        format_unknown_task_message, format_unknown_write_task_message,
    };
    use crate::bash_background::persistence::{
        create_task_layout, write_task_at, PersistedTask, TaskPaths,
    };
    use crate::config::Config;
    use crate::context::AppContext;
    use crate::harness::Harness;
    use crate::parser::TreeSitterProvider;
    use crate::persisted_format::{PersistedStore, UnsupportedPersistedFormat};
    use crate::protocol::BgTaskStatus;
    use crate::protocol::{RawRequest, Response};
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    const FUTURE_TASK: &str = "bash-0000000000000001";
    const RUNNING_TASK: &str = "bash-0000000000000002";
    const COMPLETED_TASK: &str = "bash-0000000000000003";
    const DELIVERED_TASK: &str = "bash-0000000000000004";
    const FAILED_TASK: &str = "bash-0000000000000005";
    const SESSION: &str = "restore-session";
    const FUTURE_VERSION: u64 = crate::bash_background::persistence::SCHEMA_VERSION as u64 + 1;

    #[test]
    fn running_raw_preview_is_opt_in_for_local_and_remote_pipes() {
        use crate::bash_background::persistence::{read_task, write_task};

        for remote in [false, true] {
            let fixture = RestoreFixture::new(Harness::Opencode);
            let stdout = "stdout verdict\n";
            let stderr = "build failed: https://person:synthetic-credential@example.test\n";
            fs::write(&fixture.running.stdout, stdout).unwrap();
            fs::write(&fixture.running.stderr, stderr).unwrap();
            if remote {
                let mut metadata = read_task(&fixture.running.json).unwrap();
                metadata.child_pid = None;
                metadata.remote = Some(
                    serde_json::from_value(serde_json::json!({
                        "explicit_runon": true,
                        "accepted": true,
                        "output_received": true,
                        "job_id": "550e8400-e29b-41d4-a716-446655440000",
                        "harness": "opencode",
                        "session": SESSION,
                        "stdout_len": stdout.len(),
                        "stderr_len": stderr.len(),
                        "cancel_requested": false,
                    }))
                    .unwrap(),
                );
                write_task(&fixture.running.json, &metadata).unwrap();
            }
            let (response, raw) =
                fixture.observed_reply(serde_json::json!({ "output_mode": "raw" }));
            assert_eq!(response.data["status"], "running", "{response:?}");
            assert_eq!(response.data["output_preview"], "");
            assert!(raw.contains(stdout), "{raw:?}");
            assert!(raw.contains("build failed:"), "{raw:?}");
            assert_eq!(
                raw.contains("remote job 550e8400-e29b-41d4-a716-446655440000"),
                remote
            );
            assert!(!response.data.to_string().contains("synthetic-credential"));
            assert!(!raw.contains("synthetic-credential"));
            assert!(
                raw.ends_with("A completion reminder will be delivered automatically; don't poll.")
            );
            for mode in [
                serde_json::json!({}),
                serde_json::json!({ "output_mode": "screen" }),
                serde_json::json!({ "output_mode": "both" }),
            ] {
                let (response, text) = fixture.observed_reply(mode);
                assert!(response.data.get("running_output_preview").is_none());
                assert!(response.data["output_preview"]
                    .as_str()
                    .unwrap()
                    .contains("stdout verdict"));
                assert!(!text.contains("stdout verdict"), "{text:?}");
                assert!(!text.contains("build failed:"), "{text:?}");
            }
            for (offset, stream) in [("output_offset", "output"), ("stderr_offset", "stderr")] {
                let mut params = serde_json::json!({ "output_mode": "raw" });
                params[offset] = serde_json::json!(0);
                let (page, text) = fixture.observed_reply(params);
                assert!(page.data.get("running_output_preview").is_none());
                assert!(text.contains(&format!("{stream} page")), "{text:?}");
            }
        }
    }

    #[test]
    fn running_raw_preview_only_withholds_saved_key_tasks_after_restart() {
        use crate::bash_background::persistence::{read_task, write_task};

        let fixture = RestoreFixture::new(Harness::Opencode);
        let mut metadata = read_task(&fixture.running.json).unwrap();
        metadata.completion_has_env_secrets = Some(true);
        metadata.completion_has_non_ticket_env_secrets = Some(true);
        write_task(&fixture.running.json, &metadata).unwrap();
        let params = serde_json::json!({ "output_mode": "raw" });
        let (_, text) = fixture.observed_reply(params.clone());
        assert!(text.contains("before restart"), "{text:?}");

        metadata.completion_has_secret_placeholders = Some(true);
        write_task(&fixture.running.json, &metadata).unwrap();
        let (response, text) = fixture.observed_reply(params.clone());
        assert!(
            text.contains("this task's secret values aren't available after the daemon restarted"),
            "{text:?}"
        );
        assert!(!response.data.to_string().contains("before restart"));

        fs::write(&fixture.running.stdout, "").unwrap();
        fs::write(&fixture.running.stderr, "").unwrap();
        let (response, text) = fixture.observed_reply(params);
        let (_, ordinary) = fixture.observed_reply(serde_json::json!({}));
        assert_eq!(response.data["running_output_preview"], "");
        assert_eq!(text, ordinary);
    }

    #[test]
    fn running_raw_preview_keeps_pty_raw_text() {
        use crate::bash_background::persistence::{read_task, write_task, BgMode};

        let fixture = RestoreFixture::new(Harness::Opencode);
        let mut metadata = read_task(&fixture.running.json).unwrap();
        metadata.mode = BgMode::Pty;
        write_task(&fixture.running.json, &metadata).unwrap();
        fs::write(&fixture.running.pty, "terminal bytes\r\n").unwrap();
        let (response, text) = fixture.observed_reply(serde_json::json!({ "output_mode": "raw" }));
        assert!(response.data.get("running_output_preview").is_none());
        assert_eq!(response.data["pty_raw"], "terminal bytes\r\n");
        assert!(text.contains("terminal bytes\r\n"), "{text:?}");
        assert!(text.contains("PTY task is still running."), "{text:?}");
    }

    #[test]
    fn agent_output_masks_wrapped_pty_screen_and_raw_capture() {
        use crate::bash_background::persistence::{read_task, write_task, BgMode};
        const KEY: &str = "ghp_XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX";
        let fixture = RestoreFixture::new(Harness::Opencode);
        let mut metadata = read_task(&fixture.running.json).unwrap();
        metadata.mode = BgMode::Pty;
        metadata.pty_cols = Some(18);
        metadata.pty_rows = Some(8);
        write_task(&fixture.running.json, &metadata).unwrap();
        fs::write(&fixture.running.pty, format!("before {KEY}\r\nafter\r\n")).unwrap();
        let (response, text) = fixture.observed_reply(serde_json::json!({ "output_mode": "both" }));
        assert!(response.success, "{response:?}");
        for field in ["pty_screen", "pty_raw"] {
            let view = response.data[field].as_str().unwrap();
            assert!(
                view.contains("before") && view.contains("after"),
                "{view:?}"
            );
            assert!(view.contains("<REDACTED_SECRET>"), "{view:?}");
            assert!(!view.contains("XXXX"), "{view:?}");
        }
        assert!(!text.contains("XXXX"));
        assert_eq!(
            fs::read_to_string(&fixture.running.pty).unwrap(),
            format!("before {KEY}\r\nafter\r\n")
        );
    }

    #[test]
    fn agent_output_screen_masks_a_key_that_began_above_it_and_an_open_password() {
        use crate::bash_background::persistence::{read_task, write_task, BgMode};
        let fixture = RestoreFixture::new(Harness::Opencode);
        let mut metadata = read_task(&fixture.running.json).unwrap();
        metadata.mode = BgMode::Pty;
        metadata.pty_cols = Some(80);
        metadata.pty_rows = Some(8);
        write_task(&fixture.running.json, &metadata).unwrap();
        let body = "Ab1".repeat(21) + "Z";
        let key = format!(
            "-----BEGIN PRIVATE KEY-----\r\n{}",
            format!("{body}\r\n").repeat(30)
        );
        let ending = "{\"user\":\"alice\",\"password\":\"opaque-sec";
        fs::write(&fixture.running.pty, format!("{key}{ending}")).unwrap();
        let (response, text) =
            fixture.observed_reply(serde_json::json!({ "output_mode": "screen" }));
        assert!(response.success, "{response:?}");
        assert!(text.contains("alice"), "{text:?}");
        assert!(text.contains("<REDACTED_SECRET>"), "{text:?}");
        assert!(
            !text.contains("Ab1Ab1") && !text.contains("opaque"),
            "{text:?}"
        );
    }

    #[test]
    fn agent_output_live_page_leaves_out_a_password_that_is_still_being_written() {
        use base64::Engine as _;
        let fixture = RestoreFixture::new(Harness::Opencode);
        for ending in ["{\"password\":\"opaque-sec", "GITHUB_TOKEN=ghp_opaque"] {
            let output = format!("first line\n{ending}");
            fs::write(&fixture.running.stdout, &output).unwrap();
            let (response, _) = fixture.observed_reply(serde_json::json!({ "output_offset": 0 }));
            let page = response.data["output_page_text"].as_str().unwrap();
            assert!(page.contains("first line"), "{page:?}");
            assert!(
                page.contains("left out here") && !page.contains("opaque"),
                "{page:?}"
            );
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(response.data["output_chunk_base64"].as_str().unwrap())
                .unwrap();
            assert_eq!(bytes, b"first line\n");
            assert_eq!(response.data["output_next_offset"], output.len());
        }
    }

    #[test]
    fn agent_output_page_may_start_inside_a_character() {
        let fixture = RestoreFixture::new(Harness::Opencode);
        // Long lines and more than one mask chunk, as test runners print them.
        let output = format!("{}\n", "─".repeat(120)).repeat(40);
        for path in [&fixture.running.stdout, &fixture.running.stderr] {
            fs::write(path, &output).unwrap();
        }
        for offset in 8_695..8_702 {
            let whole = (offset..).find(|&at| output.is_char_boundary(at)).unwrap();
            for (parameter, page) in [
                ("output_offset", "output_page_text"),
                ("stderr_offset", "stderr_page_text"),
            ] {
                let (response, _) =
                    fixture.observed_reply(serde_json::json!({ parameter: offset }));
                assert!(response.success, "{response:?}");
                assert_eq!(response.data[page], output[whole..], "{parameter} {offset}");
            }
        }
    }

    #[test]
    fn agent_raw_preview_of_a_running_command_may_be_cut_inside_a_character() {
        let fixture = RestoreFixture::new(Harness::Opencode);
        for shift in 0..4 {
            let output = format!("{}{}\n", "x".repeat(shift), "─🙂é".repeat(4_000));
            fs::write(&fixture.running.stdout, &output).unwrap();
            let (response, _) = fixture.observed_reply(serde_json::json!({"output_mode": "raw"}));
            assert!(response.success, "{response:?}");
        }
    }

    #[test]
    fn agent_live_page_waits_for_the_host_of_an_incomplete_url() {
        use std::io::Write as _;
        let fixture = RestoreFixture::new(Harness::Opencode);
        fs::write(
            &fixture.running.stdout,
            "ready\nhttps://user:synthetic-password",
        )
        .unwrap();
        let page = || {
            fixture
                .observed_reply(serde_json::json!({"output_offset": 0}))
                .0
                .data["output_page_text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let first = page();
        assert!(
            first.contains("ready")
                && first.contains("left out here")
                && !first.contains("synthetic-password"),
            "{first:?}"
        );
        fs::OpenOptions::new()
            .append(true)
            .open(&fixture.running.stdout)
            .unwrap()
            .write_all(b"@example.invalid\n")
            .unwrap();
        assert_eq!(page(), "ready\nhttps://***@example.invalid\n");
    }

    #[test]
    fn agent_raw_pty_masks_a_key_inside_a_long_line_and_across_a_chunk_edge() {
        use crate::bash_background::persistence::{read_task, write_task, BgMode};
        let fixture = RestoreFixture::new(Harness::Opencode);
        let mut metadata = read_task(&fixture.running.json).unwrap();
        metadata.mode = BgMode::Pty;
        write_task(&fixture.running.json, &metadata).unwrap();
        let key = format!("ghp_{}", "X".repeat(48));
        for at in [120, 4090] {
            let output = format!("{} {key} {}\n", ".".repeat(at), ".".repeat(20 * 1024 - at));
            fs::write(&fixture.running.pty, &output).unwrap();
            let expected = output.replace(&key, "<REDACTED_SECRET>");
            for params in [
                serde_json::json!({"output_mode":"raw"}),
                serde_json::json!({"output_mode":"raw", "output_offset":0}),
            ] {
                let (response, _) = fixture.observed_reply(params);
                let text = response.data["pty_raw"].as_str().unwrap();
                let end = response.data["output_next_offset"]
                    .as_u64()
                    .map_or(output.len(), |end| end as usize);
                assert!(end > at + key.len(), "{response:?}");
                assert_eq!(
                    text,
                    &expected[..end - (key.len() - "<REDACTED_SECRET>".len())]
                );
            }
        }
    }

    #[test]
    fn agent_output_page_base64_is_masked_but_offsets_count_raw_bytes() {
        use base64::Engine as _;
        let fixture = RestoreFixture::new(Harness::Opencode);
        let key = format!("ghp_{}", "X".repeat(48));
        let stderr = format!("warning: {key}\r\n");
        let stdout = format!("{}\n{key}\r\nnext\r\n", ".".repeat(9 * 1024));
        fs::write(&fixture.running.stdout, &stdout).unwrap();
        fs::write(&fixture.running.stderr, &stderr).unwrap();
        let (response, _) =
            fixture.observed_reply(serde_json::json!({"output_offset": 0, "stderr_offset": 0}));
        let decode = |key: &str| {
            base64::engine::general_purpose::STANDARD
                .decode(response.data[key].as_str().unwrap())
                .unwrap()
        };
        assert_eq!(
            decode("output_chunk_base64"),
            format!("{}\n<REDACTED_SECRET>\r\nnext\r\n", ".".repeat(9 * 1024)).as_bytes()
        );
        assert_eq!(
            decode("stderr_chunk_base64"),
            b"warning: <REDACTED_SECRET>\r\n"
        );
        assert_eq!(response.data["output_next_offset"], stdout.len());
        assert_eq!(response.data["stderr_next_offset"], stderr.len());
        assert_eq!(fs::read_to_string(&fixture.running.stdout).unwrap(), stdout);
        assert_eq!(fs::read_to_string(&fixture.running.stderr).unwrap(), stderr);
    }

    #[test]
    fn extend_timeout_validates_input_and_refuses_finished_or_read_only_calls() {
        let fixture = RestoreFixture::new(Harness::Opencode);
        let call = |id, milliseconds, observation_only| {
            let request = serde_json::from_value(serde_json::json!({
                "id": "extend-status", "command": "bash_status", "session_id": SESSION,
                "params": { "task_id": id, "extend_timeout": milliseconds },
            }))
            .unwrap();
            super::handle_with_observation_only(&request, &fixture.ctx, observation_only)
        };
        for bad in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(1.5),
        ] {
            assert_eq!(
                call(RUNNING_TASK, bad, false).data["code"],
                "invalid_request"
            );
        }
        let ms = serde_json::json!(1_000);
        let finished = call(COMPLETED_TASK, ms.clone(), false);
        assert_eq!(
            finished.data["message"],
            "Cannot extend the timeout: the task is no longer running."
        );
        let missing = call("bash-0000000000000010", ms.clone(), false);
        assert_eq!(missing.data["code"], "task_not_found");
        let observation = call(RUNNING_TASK, ms, true);
        assert_eq!(
            observation.data["message"],
            "Cannot extend a timeout from a read-only status call."
        );
    }

    #[test]
    fn extend_timeout_refusal_explains_when_a_build_job_limit_starts() {
        let req = serde_json::from_value(serde_json::json!({
            "id": "extend-status", "command": "bash_status", "session_id": SESSION,
            "params": { "task_id": RUNNING_TASK, "extend_timeout": 60_000 },
        }))
        .unwrap();
        let response = super::timeout_extension_error(
            &req,
            RUNNING_TASK,
            crate::bash_background::registry::ExtendHardKillError::Remote,
        );
        assert_eq!(response.data["code"], "timeout_extension_refused");
        assert_eq!(
            response.data["message"],
            "A build-server job's time limit can't be changed. It counts from the job's start; waiting for a free server doesn't use it up."
        );
    }

    #[test]
    fn extend_timeout_appends_one_line_to_the_normal_status() {
        use crate::bash_background::persistence::{read_task, write_task};

        let fixture = RestoreFixture::new(Harness::Opencode);
        let mut metadata = read_task(&fixture.running.json).unwrap();
        metadata.timeout_ms = Some(1_800_000);
        write_task(&fixture.running.json, &metadata).unwrap();
        let req = serde_json::from_value(serde_json::json!({
            "id": "extend-status", "command": "bash_status", "session_id": SESSION,
            "params": { "task_id": RUNNING_TASK, "extend_timeout": 60_000 },
        }))
        .unwrap();
        let response = super::handle(&req, &fixture.ctx);
        let ordinary = crate::subc_format::format_response(
            "bash_status",
            &fixture.status(RUNNING_TASK, SESSION),
            false,
        );
        let extended = crate::subc_format::format_response("bash_status", &response, false);
        assert_eq!(
            extended,
            format!("{ordinary}\nTimeout extended: the task stops at 31 minutes after launch if it is still running.")
        );
        assert_eq!(
            read_task(&fixture.running.json).unwrap().timeout_ms,
            Some(1_860_000)
        );
    }

    struct RestoreFixture {
        root: tempfile::TempDir,
        ctx: AppContext,
        future: TaskPaths,
        future_bytes: Vec<u8>,
        running: TaskPaths,
        delivered: TaskPaths,
    }

    impl RestoreFixture {
        fn new(harness: Harness) -> Self {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("project");
            fs::create_dir(&project).unwrap();
            let storage = root.path().join("storage");
            let ctx = crate::test_context(
                Box::new(TreeSitterProvider::new()),
                Config {
                    storage_dir: Some(storage.clone()),
                    project_root: Some(project.clone()),
                    harness: Some(harness.clone()),
                    ..Config::default()
                },
            );
            ctx.bash_background().set_harness(harness.clone());
            let task_storage = storage.join(harness.storage_segment());
            let future = create_task_layout(&task_storage, SESSION, FUTURE_TASK).unwrap();
            // The version header must suffice: an older reader cannot assume
            // the rest of a newer record still has its own payload shape.
            let future_bytes = serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": FUTURE_VERSION,
                "task_id": FUTURE_TASK,
                "future_payload": { "do_not_touch": true },
            }))
            .unwrap();
            fs::write(&future.paths.json, &future_bytes).unwrap();
            let normal = |task_id: &str, terminal: bool, delivered: bool| {
                let task = create_task_layout(&task_storage, SESSION, task_id).unwrap();
                let mut metadata = PersistedTask::starting(
                    task_id.into(),
                    SESSION.into(),
                    "printf output".into(),
                    project.clone(),
                    Some(project.clone()),
                    None,
                    true,
                    false,
                );
                metadata.harness = Some(harness.storage_segment());
                metadata.completion_has_secret_placeholders = Some(false);
                metadata.completion_has_env_secrets = Some(false);
                metadata.completion_has_non_ticket_env_secrets = Some(false);
                if terminal {
                    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
                    metadata.completion_delivered = delivered;
                } else {
                    // Read-only restore probes; no timeout or process group can
                    // signal the test process that stands in for a live child.
                    metadata.status = BgTaskStatus::Running;
                    metadata.child_pid = Some(std::process::id());
                }
                write_task_at(&task, &metadata).unwrap();
                fs::write(&task.paths.stdout, "stdout before restart\n").unwrap();
                fs::write(&task.paths.stderr, "stderr before restart\n").unwrap();
                task.paths
            };
            let running = normal(RUNNING_TASK, false, false);
            normal(COMPLETED_TASK, true, false);
            let delivered = normal(DELIVERED_TASK, true, true);
            let failed = create_task_layout(&task_storage, SESSION, FAILED_TASK).unwrap();
            let mut failed_metadata = PersistedTask::starting(
                FAILED_TASK.into(),
                SESSION.into(),
                "git status --short".into(),
                project.clone(),
                Some(project.clone()),
                None,
                true,
                false,
            );
            failed_metadata.harness = Some(harness.storage_segment());
            failed_metadata.mark_terminal(
                BgTaskStatus::Failed,
                None,
                Some("failed to spawn background bash command: No such file or directory".into()),
            );
            write_task_at(&failed, &failed_metadata).unwrap();
            // Bypass the GC grace period, using real artifacts rather than a
            // mocked reader, so the future record is first in the task sweep.
            let old = filetime::FileTime::from_system_time(
                SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60),
            );
            for paths in [&future.paths, &running, &delivered, &failed.paths] {
                filetime::set_file_mtime(&paths.json, old).unwrap();
            }
            Self {
                root,
                ctx,
                future: future.paths,
                future_bytes,
                running,
                delivered,
            }
        }

        fn task_storage(&self) -> std::path::PathBuf {
            crate::bash_background::task_storage_dir(&self.ctx)
        }

        fn storage(&self) -> std::path::PathBuf {
            self.root.path().join("storage")
        }

        fn status(&self, task_id: &str, session: &str) -> Response {
            let request: RawRequest = serde_json::from_value(serde_json::json!({
                "id": "restored-status", "command": "bash_status", "session_id": session,
                "params": { "task_id": task_id },
            }))
            .unwrap();
            super::handle(&request, &self.ctx)
        }

        fn observed_reply(&self, mut params: serde_json::Value) -> (Response, String) {
            use crate::subc_format::{format_response_with_context, FormatContext};

            params["task_id"] = serde_json::json!(RUNNING_TASK);
            let context = FormatContext::from_tool_call("bash_status", &params, self.root.path());
            let request = serde_json::from_value(serde_json::json!({
                "id": "raw-preview", "command": "bash_status", "session_id": SESSION, "params": params,
            })).unwrap();
            let response = super::handle_with_observation_only(&request, &self.ctx, true);
            let text = format_response_with_context("bash_status", &response, &context);
            (response, text)
        }

        fn assert_output(&self) {
            for (task_id, status) in [(RUNNING_TASK, "running"), (COMPLETED_TASK, "completed")] {
                let response = self.status(task_id, SESSION);
                assert!(response.success, "{:?}", response.data);
                assert_eq!(response.data["status"], status);
                let output = response.data["output_preview"].as_str().unwrap();
                assert!(output.contains("stdout before restart"), "{output:?}");
                assert!(output.contains("stderr before restart"), "{output:?}");
            }
            use std::io::Write;
            fs::OpenOptions::new()
                .append(true)
                .open(&self.running.stdout)
                .unwrap()
                .write_all(b"stdout after restart\n")
                .unwrap();
            let response = self.status(RUNNING_TASK, SESSION);
            assert!(
                response.data["output_preview"]
                    .as_str()
                    .unwrap()
                    .contains("stdout after restart"),
                "{:?}",
                response.data
            );
        }
    }

    impl Drop for RestoreFixture {
        fn drop(&mut self) {
            self.ctx.bash_background().detach();
        }
    }

    #[test]
    fn future_bash_task_does_not_abort_gc_or_restore() {
        for harness in [Harness::Opencode, Harness::Pi, Harness::Runner] {
            let fixture = RestoreFixture::new(harness);
            assert_eq!(
                fixture
                    .ctx
                    .bash_background()
                    .maybe_gc_persisted(&fixture.task_storage())
                    .unwrap(),
                1
            );
            assert!(
                !fixture.delivered.dir.exists(),
                "GC never reached the task after the refusal"
            );
            fixture.assert_output();
        }
    }

    #[test]
    fn restart_finished_status_survives_unavailable_store_without_replay() {
        let fixture = RestoreFixture::new(Harness::Opencode);
        fixture.ctx.finish_database_runtime_error(
            "storage_requires_newer_reader: database reader floor".into(),
            false,
        );
        assert!(fixture
            .ctx
            .database_runtime_refusal("status", "bash_status")
            .is_none());
        let response = fixture.status(COMPLETED_TASK, SESSION);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "completed");
        assert_eq!(response.data["exit_code"], 0);
        assert!(response.data["store_unavailable"]
            .as_str()
            .unwrap()
            .contains("storage_requires_newer_reader"));
        let output = response.data["output_preview"].as_str().unwrap();
        assert!(output.contains("stdout before restart"), "{output}");
        assert!(output.contains("stderr before restart"), "{output}");
        assert!(fixture.ctx.bash_background().list(0).is_empty());
        assert_eq!(
            fs::read(&fixture.future.json).unwrap(),
            fixture.future_bytes
        );
        assert!(!fixture.status(RUNNING_TASK, SESSION).success);
        fs::write(&fixture.running.exit, "7\n").unwrap();
        let exited = fixture.status(RUNNING_TASK, SESSION);
        assert!(exited.success, "{exited:?}");
        assert_eq!(exited.data["status"], "failed");
        assert_eq!(exited.data["exit_code"], 7);
        assert!(fixture.ctx.bash_background().list(0).is_empty());
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "chunk", "command": "bash_status", "session_id": SESSION,
            "params": { "task_id": RUNNING_TASK, "output_offset": 0, "stderr_offset": 0 },
        }))
        .unwrap();
        let chunk = super::handle(&request, &fixture.ctx);
        assert!(chunk.success, "{chunk:?}");
        assert_eq!(
            chunk.data["output_next_offset"],
            "stdout before restart\n".len()
        );
        assert_eq!(
            chunk.data["stderr_next_offset"],
            "stderr before restart\n".len()
        );
        assert!(!fixture.status(COMPLETED_TASK, "other-session").success);
        let refused = fixture.status(FUTURE_TASK, SESSION);
        assert!(!refused.success);
        assert_eq!(refused.data["code"], crate::persisted_format::CODE);
    }

    /// With the store unavailable, status reads the task bundle on disk. Those
    /// byte pages must stay bounded like registered-task pages, and continue
    /// at the offset actually returned.
    #[test]
    fn approved_store_unavailable_status_pages_are_bounded() {
        use base64::Engine as _;
        let fixture = RestoreFixture::new(Harness::Opencode);
        fixture.ctx.finish_database_runtime_error(
            "storage_requires_newer_reader: database reader floor".into(),
            false,
        );
        fs::write(&fixture.running.exit, "0\n").unwrap();
        let output = b"abcdefg\n".repeat(3 * 8 * 1024 + 1);
        fs::write(&fixture.running.stdout, &output).unwrap();
        let page = |offset: u64| {
            let request: RawRequest = serde_json::from_value(serde_json::json!({
                "id": "disk-page", "command": "bash_status", "session_id": SESSION,
                "params": { "task_id": RUNNING_TASK, "output_offset": offset, "stderr_offset": 0 },
            }))
            .unwrap();
            let response = super::handle(&request, &fixture.ctx);
            assert!(response.success, "{response:?}");
            assert!(response.data["store_unavailable"].is_string());
            response
        };
        let mut cursor = 0;
        let mut collected = Vec::new();
        loop {
            let response = page(cursor);
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(response.data["output_chunk_base64"].as_str().unwrap())
                .unwrap();
            assert!(
                bytes.len() <= 64 * 1024,
                "one page held {} bytes",
                bytes.len()
            );
            let next = response.data["output_next_offset"].as_u64().unwrap();
            assert_eq!(next, cursor + bytes.len() as u64);
            let has_more = response.data["output_has_more"].as_bool().unwrap();
            assert_eq!(has_more, (next as usize) < output.len());
            assert_eq!(response.data["stderr_has_more"], false);
            collected.extend(bytes);
            cursor = next;
            if !has_more {
                break;
            }
        }
        assert_eq!(collected, output);
    }

    #[test]
    fn token_boundaries_move_saved_page_cursors_without_losing_bytes() {
        use crate::bash_background::capture_cut::{read_page_with, ARTIFACT_PAGE_BYTES};
        use crate::bash_background::persistence::TaskArtifact;
        use base64::Engine as _;

        let fixture = RestoreFixture::new(Harness::Opencode);
        let key = "Az-012345_6789+/=BCDef";
        for (limit, rendered) in [
            (super::STATUS_PAGE_TEXT_BYTES, true),
            (ARTIFACT_PAGE_BYTES, false),
        ] {
            let prefix_len = limit - 10;
            let row = format!("{}\n", " ".repeat(1023));
            let prefix = format!(
                "{}{}",
                row.repeat(prefix_len / row.len()),
                " ".repeat(prefix_len % row.len())
            );
            let text = format!("{prefix}{key} tail");
            fs::write(&fixture.running.stdout, &text).unwrap();
            let page = |offset| {
                if rendered {
                    let request = serde_json::from_value(serde_json::json!({
                        "id": "key-page", "command": "bash_status", "session_id": SESSION,
                        "params": { "task_id": RUNNING_TASK, "output_offset": offset },
                    }))
                    .unwrap();
                    let response = super::handle(&request, &fixture.ctx);
                    assert!(response.success, "{response:?}");
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(response.data["output_chunk_base64"].as_str().unwrap())
                        .unwrap();
                    assert_eq!(
                        response.data["output_page_text"],
                        std::str::from_utf8(&bytes).unwrap()
                    );
                    (
                        bytes,
                        response.data["output_next_offset"].as_u64().unwrap(),
                        response.data["output_has_more"].as_bool().unwrap(),
                    )
                } else {
                    let page =
                        read_page_with(&fixture.running, TaskArtifact::Stdout, offset, || {})
                            .unwrap();
                    (page.bytes, page.next_offset, page.has_more)
                }
            };
            let (mut first, next, has_more) = page(0);
            assert_eq!(first, prefix.as_bytes());
            assert_eq!(next, prefix.len() as u64);
            assert!(has_more);
            let (second, next, has_more) = page(next);
            assert_eq!(second, format!("{key} tail").as_bytes());
            assert_eq!(next, text.len() as u64);
            assert!(!has_more);
            first.extend(second);
            assert_eq!(first, text.as_bytes());
            assert_eq!(page(limit as u64).0, &text.as_bytes()[limit..]);
        }
    }

    #[test]
    fn finished_status_byte_page_excludes_compressed_snapshot() {
        use crate::bash_background::persistence::{read_task_at, resolve_task};
        use crate::compress::{compress_with_registry_exit_code, toml_filter::FilterRegistry};
        use base64::Engine as _;

        const OFFSET: usize = 8192;
        const FIRST: &str = " ✓ first.test.ts (13 tests)\n Test Files  1 passed (1)\n      Tests  13 passed (13)\n   Duration  100ms\n";
        const SECOND: &str = " ✓ second.test.ts (1 test)\n Test Files  1 passed (1)\n      Tests  1 passed (1)\n   Duration  150ms\n";

        let fixture = RestoreFixture::new(Harness::Opencode);
        let task = resolve_task(&fixture.task_storage(), SESSION, COMPLETED_TASK).unwrap();
        let mut metadata = read_task_at(&task).unwrap();
        metadata.compressed = true;
        write_task_at(&task, &metadata).unwrap();
        let stdout = format!("{FIRST}{}{SECOND}", "test output filler row\n".repeat(500));
        fs::write(&task.paths.stdout, &stdout).unwrap();
        fixture.ctx.bash_background().set_compressor_with_exit_code(
            |command, output, exit_code| {
                compress_with_registry_exit_code(
                    command,
                    &output,
                    exit_code,
                    &FilterRegistry::default(),
                )
            },
        );

        let snapshot = fixture.status(COMPLETED_TASK, SESSION);
        assert!(snapshot.success, "{snapshot:?}");
        assert!(snapshot.data["bash_output_list_envelope"].is_object());
        assert!(snapshot.data["output_preview"]
            .as_str()
            .unwrap()
            .contains("first.test.ts"));

        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "finished-page", "command": "bash_status", "session_id": SESSION,
            "params": { "task_id": COMPLETED_TASK, "output_offset": OFFSET },
        }))
        .unwrap();
        let page = super::handle(&request, &fixture.ctx);
        assert!(page.success, "{page:?}");
        assert_eq!(page.data["output_page_text"], &stdout[OFFSET..]);
        assert_eq!(page.data["output_next_offset"], stdout.len());
        assert_eq!(page.data["output_has_more"], false);
        let raw = base64::engine::general_purpose::STANDARD
            .decode(page.data["output_chunk_base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(raw, stdout.as_bytes()[OFFSET..]);
        for field in [
            "bash_output_list_envelope",
            "output_preview",
            "output_truncated",
        ] {
            assert!(page.data.get(field).is_none(), "page leaked {field}");
        }
    }

    #[test]
    fn status_pages_fit_in_the_rendered_reply_and_continue_both_streams() {
        use base64::Engine as _;
        let fixture = RestoreFixture::new(Harness::Opencode);
        let stdout = "stdout fixture row: café\n".repeat(3_100);
        let stderr = "stderr fixture row: 🦀\n".repeat(3_200);
        fs::write(&fixture.running.stdout, &stdout).unwrap();
        fs::write(&fixture.running.stderr, &stderr).unwrap();

        let mut offsets = [0; 2];
        for _ in 0..32 {
            let request: RawRequest = serde_json::from_value(serde_json::json!({
                "id": "rendered-page", "command": "bash_status", "session_id": SESSION,
                "params": { "task_id": RUNNING_TASK, "output_offset": offsets[0], "stderr_offset": offsets[1] },
            }))
            .unwrap();
            let response = super::handle(&request, &fixture.ctx);
            assert!(response.success, "{response:?}");
            let rendered = crate::subc_format::format_response("bash_status", &response, false);
            let mut delivered = rendered.clone();
            crate::tool_output::cap(
                &fixture.ctx,
                SESSION,
                "bash_status",
                &response,
                &mut delivered,
            );
            assert_eq!(delivered.len(), rendered.len(), "transport cut the page");
            for (index, (stream, cursor, original)) in [
                ("output", "outputOffset", &stdout),
                ("stderr", "stderrOffset", &stderr),
            ]
            .into_iter()
            .enumerate()
            {
                let next = response.data[format!("{stream}_next_offset")]
                    .as_u64()
                    .unwrap() as usize;
                let has_more = next < original.len();
                assert_eq!(response.data[format!("{stream}_has_more")], has_more);
                let expected = &original[offsets[index]..next];
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(
                        response.data[format!("{stream}_chunk_base64")]
                            .as_str()
                            .unwrap(),
                    )
                    .unwrap();
                assert_eq!(raw, expected.as_bytes());
                assert!(
                    delivered.contains(&format!(
                        "{stream} page (next {cursor}: {next}, has_more: {has_more}):\n{expected}"
                    )),
                    "{stream} cursor does not match the delivered bytes"
                );
                if offsets[index] < original.len() {
                    assert!(next > offsets[index], "{stream} cursor did not advance");
                }
                offsets[index] = next;
            }
            if offsets == [stdout.len(), stderr.len()] {
                return;
            }
        }
        panic!("paging did not reach both ends: {offsets:?}");
    }

    #[test]
    fn future_bash_task_restore_preserves_output_even_after_failed_gc() {
        for harness in [Harness::Opencode, Harness::Pi, Harness::Runner] {
            let fixture = RestoreFixture::new(harness);
            // A GC error was detached from replay even before per-record skip
            // handling. Exercise restore regardless of that sweep's result.
            let _ = fixture
                .ctx
                .bash_background()
                .maybe_gc_persisted(&fixture.task_storage());
            fixture.assert_output();
        }
    }

    #[test]
    fn future_bash_task_is_skipped_byte_identical() {
        let fixture = RestoreFixture::new(Harness::Opencode);
        fixture
            .ctx
            .bash_background()
            .replay_session(&fixture.task_storage(), SESSION)
            .unwrap();
        fixture
            .ctx
            .bash_background()
            .maybe_gc_persisted(&fixture.task_storage())
            .unwrap();
        assert_eq!(
            fs::read(&fixture.future.json).unwrap(),
            fixture.future_bytes
        );
        assert!(!fixture
            .task_storage()
            .join("bash-tasks-quarantine")
            .exists());
        let refusal = crate::persisted_format::refusal_covering(
            PersistedStore::BashTask,
            &fixture.future.json,
        )
        .unwrap();
        assert_eq!(refusal.found, FUTURE_VERSION);
        assert!(refusal.to_string().contains(FUTURE_TASK));
    }

    #[test]
    fn future_bash_task_refusal_is_task_scoped() {
        let fixture = RestoreFixture::new(Harness::Opencode);
        let response = fixture.status(FUTURE_TASK, SESSION);
        assert!(!response.success);
        assert_eq!(response.data["code"], crate::persisted_format::CODE);
        let message = response.data["message"].as_str().unwrap();
        assert!(
            message.contains(FUTURE_TASK)
                && message.contains(&format!("format version {FUTURE_VERSION}")),
            "{message}"
        );
        let health = fixture.ctx.build_status_snapshot();
        assert!(!health["degraded_reasons"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(
                "storage_requires_newer_reader:bash_task"
            )));
        assert!(
            health["storage_refusals"]
                .as_array()
                .unwrap()
                .iter()
                .any(|refusal| { refusal["path"] == fixture.future.json.display().to_string() }),
            "{health}"
        );
        assert_eq!(
            fixture
                .status("bash-000000000000ffff", "other-session")
                .data["code"],
            "task_not_found"
        );
        fixture.assert_output();

        let floor = UnsupportedPersistedFormat::floor(
            PersistedStore::BashTask,
            fixture.storage().join(crate::reader_floor::FLOOR_FILE),
            FUTURE_VERSION,
        );
        crate::persisted_format::record(&floor, &fixture.storage());
        let health = fixture.ctx.build_status_snapshot();
        assert!(health["degraded_reasons"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(
                "storage_requires_newer_reader:bash_task"
            )));
    }

    #[test]
    fn future_bash_task_refusal_clears_after_removal() {
        for remove in [false, true] {
            let fixture = RestoreFixture::new(Harness::Runner);
            fixture.status(FUTURE_TASK, SESSION);
            assert!(crate::persisted_format::refusal_covering(
                PersistedStore::BashTask,
                &fixture.future.json
            )
            .is_some());
            // Cover both a removed metadata file and a removed whole session;
            // neither will be re-read by task discovery on the next sweep.
            let path: &Path = if remove {
                &fixture.future.session_dir
            } else {
                &fixture.future.json
            };
            if remove {
                fs::remove_dir_all(path).unwrap();
            } else {
                fs::remove_file(path).unwrap();
            }
            fixture
                .ctx
                .bash_background()
                .maybe_gc_persisted(&fixture.task_storage())
                .unwrap();
            assert!(crate::persisted_format::refusal_covering(
                PersistedStore::BashTask,
                &fixture.future.json
            )
            .is_none());
            assert!(crate::persisted_format::refusals_under(&fixture.storage()).is_empty());
            let health = fixture.ctx.build_status_snapshot();
            assert!(health["storage_refusals"].as_array().unwrap().is_empty());
        }
    }

    #[test]
    fn bash_status_returns_failed_task_reason_in_structured_data() {
        let fixture = RestoreFixture::new(Harness::Pi);

        let response = fixture.status(FAILED_TASK, SESSION);

        assert!(response.success, "{:?}", response.data);
        assert_eq!(response.data["status"], "failed");
        assert_eq!(
            response.data["status_reason"],
            "failed to spawn background bash command: No such file or directory"
        );
    }

    #[test]
    fn bash_status_renders_timeout_cleanup_warning_from_persisted_task() {
        const STOPPED: &str =
            "AFT could not confirm that all child processes stopped; some may still be running.";
        const WARNING: &str = "The command timed out. AFT could not confirm that all child processes stopped; some may still be running.";
        let fixture = RestoreFixture::new(Harness::Pi);
        let project = fixture.root.path().join("project");
        use BgTaskStatus::{Completed, Failed, FateUnknown, Killed, TimedOut};
        for (task_id, status, exit, survivors, expected_warning) in [
            ("bash-0000000000000006", TimedOut, 124, 1, Some(WARNING)),
            ("bash-0000000000000007", TimedOut, 124, 0, None),
            ("bash-0000000000000008", Killed, 137, 1, Some(STOPPED)),
            ("bash-0000000000000009", Killed, 137, 0, None),
            ("bash-000000000000000a", Failed, 137, 1, Some(STOPPED)),
            ("bash-000000000000000b", FateUnknown, 137, 1, None),
            ("bash-000000000000000c", Completed, 0, 1, None),
        ] {
            let layout = create_task_layout(&fixture.task_storage(), SESSION, task_id).unwrap();
            let mut metadata = PersistedTask::starting(
                task_id.into(),
                SESSION.into(),
                "printf output".into(),
                project.clone(),
                Some(project.clone()),
                Some(30_000),
                true,
                false,
            );
            metadata.harness = Some(Harness::Pi.storage_segment());
            metadata.mark_terminal(status.clone(), Some(exit), None);
            let mut metadata = serde_json::to_value(metadata).unwrap();
            metadata["timeout_cleanup"] = serde_json::json!({
                "incomplete": false,
                "observed_survivors": survivors,
            });
            write_task_at(&layout, &serde_json::from_value(metadata).unwrap()).unwrap();
            fs::write(&layout.paths.stdout, "output").unwrap();

            let response = fixture.status(task_id, SESSION);
            assert!(response.success, "{:?}", response.data);
            assert_eq!(
                response.data["status"],
                serde_json::to_value(&status).unwrap()
            );
            assert_eq!(response.data["exit_code"], exit);
            assert_eq!(
                response
                    .data
                    .get("timeout_cleanup_warning")
                    .map(|v| v.as_str().unwrap()),
                expected_warning,
            );
            let preview = response.data["output_preview"].as_str().unwrap();
            assert!(
                preview.contains("output") && !preview.contains(STOPPED),
                "{preview}"
            );
            let text = crate::subc_format::format_response("bash_status", &response, false);
            assert_eq!(
                text.lines()
                    .filter(|line| line.contains(STOPPED))
                    .collect::<Vec<_>>(),
                expected_warning.into_iter().collect::<Vec<_>>(),
                "{text}"
            );
        }
    }

    #[test]
    fn unknown_task_messages_are_one_line_and_name_the_command_tool() {
        assert_eq!(
            format_unknown_polled_task_message("bash-unknown", "bash"),
            "background task not found: bash-unknown. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`."
        );
        assert_eq!(
            format_unknown_write_task_message("x", "bash"),
            "background task not found: x. To run a command, use `bash`; `bash_write` only types into a task that `bash` started."
        );
        // A host that serves the command tool under another name gets that
        // name, so the redirect points at a tool the agent can actually call.
        assert_eq!(
            format_unknown_write_task_message("x", "shell"),
            "background task not found: x. To run a command, use `shell`; `bash_write` only types into a task that `shell` started."
        );
        // The `bash` call paths whose own task vanished keep the rerun advice.
        assert!(format_unknown_task_message("bash-unknown")
            .ends_with("re-run the command instead of polling."));
    }

    #[test]
    fn bash_status_unknown_id_reply_is_one_line_naming_bash() {
        let fixture = RestoreFixture::new(Harness::Opencode);
        let response = fixture.status("noop", SESSION);
        assert!(!response.success, "{:?}", response.data);
        assert_eq!(response.data["code"], "task_not_found");
        let message = response.data["message"].as_str().unwrap();
        assert_eq!(
            message,
            "background task not found: noop. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`."
        );
        assert!(!message.contains('\n'), "{message:?}");

        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "served-name-status", "command": "bash_status", "session_id": SESSION,
            "host_tool_names": { "bash": "shell" },
            "params": { "task_id": "noop" },
        }))
        .unwrap();
        let response = super::handle(&request, &fixture.ctx);
        assert_eq!(response.data["code"], "task_not_found");
        assert!(
            response.data["message"]
                .as_str()
                .unwrap()
                .ends_with("To run a command, use `shell`."),
            "{:?}",
            response.data
        );
    }

    #[test]
    fn erased_task_message_steers_agents_to_stop_polling() {
        let message = format_erased_task_message("bash-erased");
        assert!(message.contains("background task row was erased: bash-erased"));
        assert!(message.contains("stop polling this ID"));
        assert!(!message.contains(super::UNKNOWN_TASK_GUIDANCE));
    }
}
