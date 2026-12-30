pub(crate) mod commands;
#[cfg(feature = "test-hooks")]
use crate::{conformance_custody_gate, conformance_read_gate};
use aft::context::AppContext;
use aft::protocol::{RawRequest, Response};

pub(crate) type Dispatch = fn(RawRequest, &AppContext) -> Response;

pub(crate) fn cancelled_deferred_response(request_id: &str, command: &str) -> Response {
    Response::error(
        request_id,
        "request_cancelled",
        format!("{command} request cancelled because its route closed."),
    )
}

#[cfg(test)]
thread_local! {
    /// Runs inside `dispatch` after the request pinned its config snapshot.
    pub(crate) static DISPATCH_CONFIG_PROBE: std::cell::RefCell<Option<Box<dyn Fn(&AppContext)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn dispatch_config_probe_for_test(ctx: &AppContext) {
    DISPATCH_CONFIG_PROBE.with(|probe| {
        if let Some(probe) = probe.borrow().as_ref() {
            probe(ctx);
        }
    });
}

pub(crate) fn dispatch(req: RawRequest, ctx: &AppContext) -> Response {
    with_standalone_history(req, ctx, |req| {
        aft::native_route::with_native_route(req, ctx, dispatch_on_route)
    })
}

pub(crate) fn with_standalone_history(
    req: RawRequest,
    ctx: &AppContext,
    run: impl FnOnce(RawRequest) -> Response,
) -> Response {
    use aft::backup::boundary::current_history_admission;
    let (name, params) = standalone_history_inputs(&req);
    if !aft::commands::history_access::uses_history(name, params) {
        return run(req);
    }
    let _config = ctx.pin_config();
    let admission = ctx.admit_local_history(ctx.config().harness.as_ref());
    if let Some(response) = aft::commands::history_access::refusal(admission, name, params, &req.id)
    {
        return response;
    }
    let install = current_history_admission().is_none().then_some(admission);
    run_with_history(install, || run(req))
}

pub(crate) fn standalone_history_inputs(req: &RawRequest) -> (&str, &serde_json::Value) {
    let name = tool_call_name(&req).unwrap_or(&req.command);
    let params = if req.command == "tool_call" {
        req.params
            .get("arguments")
            .or_else(|| req.params.get("args"))
            .unwrap_or(&req.params)
    } else {
        &req.params
    };
    (name, params)
}

pub(crate) fn run_with_history<R>(
    admission: Option<aft::backup::boundary::HistoryAdmission>,
    run: impl FnOnce() -> R,
) -> R {
    if let Some(admission) = admission {
        aft::backup::boundary::with_history_admission(admission, run)
    } else {
        run()
    }
}

fn dispatch_on_route(req: RawRequest, ctx: &AppContext) -> Response {
    AppContext::explain_damage(dispatch_on_route_inner(req, ctx))
}

fn dispatch_on_route_inner(req: RawRequest, ctx: &AppContext) -> Response {
    #[cfg(feature = "test-hooks")]
    {
        conformance_read_gate::wait(&req);
        conformance_custody_gate::enter(&req);
    }
    if req.worker_session() {
        ctx.disable_rust_cargo_for_worker();
    }
    if let Some(response) = ctx.database_runtime_refusal(&req.id, &req.command) {
        return response;
    }
    // Every read of `ctx.config()` in this request sees the snapshot published
    // when it was admitted, so a live config reload switches over between
    // requests, never in the middle of one (path restriction, sandbox).
    let _config_pin = ctx.pin_config();
    #[cfg(test)]
    dispatch_config_probe_for_test(ctx);
    let (watcher_pending, callgraph_pending) =
        aft::response_finalize::query_pending(ctx, &req.command);
    let requester = (req.id.clone(), req.session().to_owned());
    let _finish_undo_steps = (req.command != "configure"
        && !aft::run_tool_call::is_read_only_request(&req))
    .then(|| aft::run_tool_call::FinishUndoSteps(ctx));
    let close_data_walks = matches!(
        req.command.as_str(),
        "grep" | "glob" | "semantic_search" | "outline" | "zoom"
    ) && ctx.config().sandbox.close_cortexkit_data;
    let _read_deny = ctx.read_deny_guard();
    let _shares = ctx.network_share_guard(&req.id);
    let _own_workspace = ctx.own_workspace_guard();
    let _judged = ctx.judged_request_guard();
    let wraps_tool = req.command == "tool_call";
    let mut response =
        aft::context::confinement::with_closed_cortexkit_data(close_data_walks, || {
            // An implicit search root needs the same check as an explicit path.
            if (close_data_walks || aft::context::confinement::read_deny::current().is_some())
                && req.command == "semantic_search"
                && req.params["path"]
                    .as_str()
                    .is_none_or(|path| path.trim().is_empty())
            {
                if let Some(root) = ctx.config().project_root.as_deref() {
                    if let Err(refusal) = aft::context::confinement::check_walk_root(&req.id, root)
                    {
                        return refusal;
                    }
                }
            }
            dispatch_command(req, ctx)
        });
    if !wraps_tool {
        aft::context::confinement::count_denied(&mut response);
    }
    aft::response_finalize::attach_watcher_query_gap(&mut response, watcher_pending);
    aft::response_finalize::attach_request_callgraph_pending_gaps(
        &mut response,
        callgraph_pending.as_ref(),
        ctx,
        &requester.0,
        &requester.1,
    );
    response
}

fn dispatch_command(req: RawRequest, ctx: &AppContext) -> Response {
    aft::commands::tool_call::register_dispatch(dispatch);
    // A parent folder session answers index-backed commands from its child
    // repositories' own indexes (grep and glob fan out inside their handlers).
    if let Some(response) = aft::commands::parent_query::route(&req, ctx) {
        return response;
    }
    match req.command.as_str() {
        "ping" => commands::handle_ping(&req),
        "version" => commands::handle_version(&req),
        "echo" => commands::handle_echo(&req),
        "tool_call" => aft::commands::tool_call::handle(&req, ctx),
        // Registration never depends on runtime gates, so a registered bash
        // tool or companion reports the gate instead of disappearing.
        "bash" | "powershell" | "bash_status" | "bash_kill" | "bash_write"
            if !ctx.config().bash.enabled =>
        {
            Response::error(
                &req.id,
                "bash_disabled",
            "Shell execution is disabled. Use another available tool or ask the person to enable shell execution.",
            )
        }
        "inspect" if !ctx.config().inspect.enabled => Response::error(
            &req.id,
            "inspect_disabled",
            "Inspection is disabled. Use another available check or ask the person to enable inspection.",
        ),
        "bash" | "powershell" => aft::commands::bash::handle(&req, ctx),
        "bash_abort_inflight" => aft::commands::bash_abort_inflight::handle(&req, ctx),
        "bash_artifact_owned" => aft::commands::bash_artifact_owned::handle(&req, ctx),
        "outside_grant_covers" => aft::commands::outside_grant_covers::handle(&req, ctx),
        "bash_owned_tasks" => aft::commands::bash_owned_tasks::handle(&req, ctx),
        "bash_wake_sessions" => commands::handle_bash_wake_sessions(&req, ctx),
        "bash_drain_completions" => aft::commands::bash_drain_completions::handle(&req, ctx),
        "bash_ack_completions" => aft::commands::bash_drain_completions::handle_ack(&req, ctx),
        "bash_status" => aft::commands::bash_status::handle(&req, ctx),
        "bash_notify" => aft::commands::bash_notify::handle(&req, ctx),
        "bash_unnotify" => aft::commands::bash_notify::handle_unnotify(&req, ctx),
        "bash_promote" => aft::commands::bash_promote::handle(&req, ctx),
        "bash_wait_detach" => aft::commands::bash_wait_detach::handle(&req, ctx),
        "bash_regex_match" => aft::commands::bash_regex_match::handle(&req),
        "bash_kill" => aft::commands::bash_kill::handle(&req, ctx),
        "bash_write" => aft::commands::bash_write::handle(&req, ctx),
        "db_get_state" => aft::commands::state::handle_db_get_state(&req, ctx),
        "db_set_state" => aft::commands::state::handle_db_set_state(&req, ctx),
        "db_get_host_state" => aft::commands::state::handle_db_get_host_state(&req, ctx),
        "db_set_host_state" => aft::commands::state::handle_db_set_host_state(&req, ctx),
        "outline" => aft::commands::outline::handle_outline(&req, ctx),
        "zoom" => aft::commands::zoom::handle_zoom(&req, ctx),
        "read" => aft::commands::read::handle_read(&req, ctx),
        "undo" => aft::commands::undo::handle_undo(&req, ctx),
        "undo_preview" => aft::commands::undo::handle_undo_preview(&req, ctx),
        "edit_history" => aft::commands::edit_history::handle_edit_history(&req, ctx),
        "checkpoint" => aft::commands::checkpoint::handle_checkpoint(&req, ctx),
        "checkpoint_paths" => aft::commands::checkpoint::handle_checkpoint_paths(&req, ctx),
        "restore_checkpoint" => {
            aft::commands::restore_checkpoint::handle_restore_checkpoint(&req, ctx)
        }
        "list_checkpoints" => aft::commands::list_checkpoints::handle_list_checkpoints(&req, ctx),
        "safety_purge" => aft::commands::safety_purge::handle_safety_purge(&req, ctx),
        "safety_purge_paths" => aft::commands::safety_purge::handle_safety_purge_paths(&req, ctx),
        "apply_patch" => aft::commands::apply_patch::handle_apply_patch(&req, ctx),
        "hashline_preflight" => aft::commands::hashline::handle_preflight(&req, ctx),
        "hashline_edit" => aft::commands::hashline::handle_edit(&req, ctx),
        "write" => aft::commands::write::handle_write(&req, ctx),
        "delete_file" => aft::commands::delete_file::handle_delete_file(&req, ctx),
        "move_file" => aft::commands::move_file::handle_move_file(&req, ctx),
        "edit_symbol" => aft::commands::edit_symbol::handle_edit_symbol(&req, ctx),
        "edit_match" => aft::commands::edit_match::handle_edit_match(&req, ctx),
        "batch" => aft::commands::batch::handle_batch(&req, ctx),
        "configure" => commands::handle_configure(&req, ctx),
        "glob" => aft::commands::glob::handle_glob(&req, ctx),
        "grep" => aft::commands::grep::handle_grep(&req, ctx),
        "semantic_search" => commands::handle_semantic_search(&req, ctx),
        "status" => aft::commands::status::handle_status(&req, ctx),
        "list_filters" => aft::commands::list_filters::handle_list_filters(&req, ctx),
        "trust_filter_project" => {
            aft::commands::trust_filter_project::handle_trust_filter_project(&req, ctx)
        }
        "untrust_filter_project" => {
            aft::commands::untrust_filter_project::handle_untrust_filter_project(&req, ctx)
        }
        "call_tree" => aft::commands::call_tree::handle_call_tree(&req, ctx),
        "callers" => aft::commands::callers::handle_callers(&req, ctx),
        "trace_to" => aft::commands::trace_to::handle_trace_to(&req, ctx),
        "trace_to_symbol" => aft::commands::trace_to_symbol::handle_trace_to_symbol(&req, ctx),
        "impact" => aft::commands::impact::handle_impact(&req, ctx),
        "trace_data" => aft::commands::trace_data::handle_trace_data(&req, ctx),
        "move_symbol" => aft::commands::move_symbol::handle_move_symbol(&req, ctx),
        "extract_function" => aft::commands::extract_function::handle_extract_function(&req, ctx),
        "inline_symbol" => aft::commands::inline_symbol::handle_inline_symbol(&req, ctx),
        "inspect" => aft::commands::inspect::handle_inspect(&req, ctx),
        aft::commands::health_digest::HEALTH_DIGEST_OPERATION => {
            aft::commands::health_digest::handle_health_digest(&req, ctx)
        }
        aft::commands::memory_census::MEMORY_CENSUS_OPERATION => {
            aft::commands::memory_census::handle_memory_census(&req, ctx)
        }
        "inspect_tier2_run" => aft::commands::inspect::handle_inspect_tier2_run(&req, ctx),
        "git_conflicts" => aft::commands::conflicts::handle_git_conflicts(ctx, &req),
        "ast_search" => aft::commands::ast_search::handle_ast_search(&req, ctx),
        "ast_replace" => aft::commands::ast_replace::handle_ast_replace(&req, ctx),
        "lsp_diagnostics" => aft::commands::lsp_diagnostics::handle_lsp_diagnostics(&req, ctx),
        "lsp_inspect" => aft::commands::lsp_inspect::handle_lsp_inspect(&req, ctx),
        "lsp_hover" => aft::commands::lsp_hover::handle_lsp_hover(&req, ctx),
        "lsp_goto_definition" => {
            aft::commands::lsp_goto_definition::handle_lsp_goto_definition(&req, ctx)
        }
        "lsp_find_references" => {
            aft::commands::lsp_find_references::handle_lsp_find_references(&req, ctx)
        }
        "lsp_prepare_rename" => {
            aft::commands::lsp_prepare_rename::handle_lsp_prepare_rename(&req, ctx)
        }
        "lsp_rename" => aft::commands::lsp_rename::handle_lsp_rename(&req, ctx),
        // NOTE: "snapshot" must remain in the production binary because integration tests in
        // crates/aft/tests/integration/ spawn the compiled binary as a subprocess and send
        // "snapshot" commands through the stdin/stdout protocol. A #[cfg(test)] gate would
        // only affect unit-test compilation and would not exclude this arm from the binary
        // that integration tests execute. See: crates/aft/tests/integration/safety_test.rs
        "snapshot" => commands::handle_snapshot(&req, ctx),
        "release_edit_registration" => commands::handle_release_edit_registration(&req, ctx),
        _ => {
            aft::slog_warn!("unknown command: {}", req.command);
            Response::error(
                &req.id,
                "unknown_command",
                format!("unknown command: {}", req.command),
            )
        }
    }
}

#[cfg(feature = "stdin-loop")]
pub(crate) fn attach_command_for_request(req: &RawRequest) -> String {
    if req.command == "tool_call" {
        req.params
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or("tool_call")
            .to_string()
    } else {
        req.command.clone()
    }
}

pub(crate) fn tool_call_name(req: &RawRequest) -> Option<&str> {
    (req.command == "tool_call")
        .then(|| req.params.get("name").and_then(serde_json::Value::as_str))
        .flatten()
}

#[cfg(test)]
mod config_pin_tests {
    use super::{dispatch, DISPATCH_CONFIG_PROBE};
    use aft::config::Config;
    use aft::context::AppContext;
    use aft::parser::TreeSitterProvider;
    use aft::protocol::RawRequest;
    use std::sync::{Arc, Mutex};

    #[test]
    fn dispatch_keeps_the_config_it_was_admitted_with() {
        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config::default()),
        )
        .with_test_checkpoint_store();
        assert_eq!(
            ctx.config().file_access.outside_project,
            aft_base::config::OutsideProject::AskToChange
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_in_probe = Arc::clone(&seen);
        DISPATCH_CONFIG_PROBE.with(|probe| {
            *probe.borrow_mut() = Some(Box::new(move |ctx: &AppContext| {
                seen_in_probe.lock().unwrap().push(
                    ctx.config().file_access.outside_project
                        == aft_base::config::OutsideProject::Refuse,
                );
                // A live config reload publishes from another thread while
                // this request is running.
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        ctx.update_config(|config| {
                            config.file_access.outside_project =
                                aft_base::config::OutsideProject::Refuse
                        })
                    });
                });
                seen_in_probe.lock().unwrap().push(
                    ctx.config().file_access.outside_project
                        == aft_base::config::OutsideProject::Refuse,
                );
            }));
        });
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "pin",
            "command": "ping",
        }))
        .unwrap();
        let response = dispatch(request, &ctx);
        DISPATCH_CONFIG_PROBE.with(|probe| probe.borrow_mut().take());

        assert!(response.success);
        assert_eq!(*seen.lock().unwrap(), vec![false, false]);
        // The next request sees the publication.
        assert_eq!(
            ctx.config().file_access.outside_project,
            aft_base::config::OutsideProject::Refuse
        );
    }
}
