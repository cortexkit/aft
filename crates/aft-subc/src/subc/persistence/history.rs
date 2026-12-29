use super::super::{access_grants, flow_read, AppContext, RawRequest, Response, RouteIdentity};
use crate::backup::namespace::{self, Access, AgentHistory, EnterError, HeadRoute};

fn head(identity: &RouteIdentity) -> Option<HeadRoute<'_>> {
    if flow_read::is_head_read_route(identity) {
        return None;
    }
    // A codemode run's stamp controls when the run ends. Attribute its
    // edits to its owning head route rather than to that run stamp.
    let identity = match identity.run_owner.as_deref() {
        Some(owner) if owner.is_worker_run() => return None,
        Some(owner) => &owner.owner_route,
        None => identity,
    };
    let stamp = identity.scope.as_ref()?;
    let (native, agent) = namespace::managed_head(&identity.harness, &identity.session, stamp)?;
    Some(HeadRoute {
        native,
        agent,
        owner: access_grants::scope_key(identity).owner,
        scope_ref: &stamp.scope_ref,
        epoch: stamp.scope_epoch,
    })
}

fn is_history_read(command: &str) -> bool {
    matches!(
        command,
        "undo_preview"
            | "edit_history"
            | "list_checkpoints"
            | "checkpoint_paths"
            | "safety_purge_paths"
            | "status"
    )
}

fn is_unrelated(command: &str) -> bool {
    matches!(
        command,
        "bash"
            | "powershell"
            | "bash_abort_inflight"
            | "bash_ack_completions"
            | "bash_artifact_owned"
            | "bash_drain_completions"
            | "bash_kill"
            | "bash_notify"
            | "bash_owned_tasks"
            | "bash_promote"
            | "bash_regex_match"
            | "bash_status"
            | "bash_unnotify"
            | "bash_wait_detach"
            | "bash_wake_sessions"
            | "bash_write"
            | "outside_grant_covers"
            | "bg_events"
            | "ping"
            | "version"
            | "echo"
            | "configure"
            | "cancel_request"
            | "release_edit_registration"
            | "read"
            | "grep"
            | "glob"
            | "outline"
            | "zoom"
            | "search"
            | "semantic_search"
            | "inspect"
            | "inspect_tier2_run"
            | "conflicts"
            | "git_conflicts"
            | "ast_search"
            | "ast_grep"
            | "callgraph"
            | "callers"
            | "impact"
            | "call_tree"
            | "trace_to"
            | "trace_to_symbol"
            | "trace_data"
            | "lsp_diagnostics"
            | "lsp_inspect"
            | "lsp_hover"
            | "lsp_goto_definition"
            | "lsp_find_references"
            | "lsp_prepare_rename"
            | "hashline_preflight"
            | "list_filters"
            | "trust_filter_project"
            | "untrust_filter_project"
            | "db_get_state"
            | "db_set_state"
            | "db_get_host_state"
            | "db_set_host_state"
            | crate::commands::health_digest::HEALTH_DIGEST_OPERATION
            | crate::commands::memory_census::MEMORY_CENSUS_OPERATION
            // The wrapper itself has no history; run_dispatch classifies its inner command.
            | "tool_call"
    )
}

pub(in crate::subc) fn run_dispatch(
    identity: &RouteIdentity,
    ctx: &AppContext,
    request: RawRequest,
    dispatch: &crate::run_tool_call::DispatchFn<'_>,
) -> Response {
    if request.command == "tool_call" {
        return crate::commands::tool_call::handle_on_route(&request, ctx, &|inner, ctx| {
            run(
                identity,
                ctx,
                inner,
                |request| dispatch(request, ctx),
                |response| response,
            )
        });
    }
    run(
        identity,
        ctx,
        request,
        |request| dispatch(request, ctx),
        |response| response,
    )
}

pub(in crate::subc) fn admit(
    ctx: &AppContext,
    harness: &str,
) -> crate::backup::boundary::HistoryAdmission {
    ctx.admit_local_history(harness.parse().ok().as_ref())
}

pub(in crate::subc) fn run<R>(
    identity: &RouteIdentity,
    ctx: &AppContext,
    request: RawRequest,
    dispatch: impl FnOnce(RawRequest) -> R,
    refuse: impl FnOnce(Response) -> R,
) -> R {
    use crate::backup::boundary::{current_history_admission, with_history_admission};
    if is_unrelated(&request.command) {
        return namespace::with_request_harness(&identity.harness, || dispatch(request));
    }
    let admission = admit(ctx, &identity.harness);
    if let Some(response) = crate::commands::history_access::refusal(
        admission,
        &request.command,
        &request.params,
        &request.id,
    ) {
        return refuse(response);
    }
    let run = || run_with_lease(identity, ctx, request, dispatch, refuse);
    if current_history_admission().is_some() {
        run()
    } else {
        with_history_admission(admission, run)
    }
}

fn run_with_lease<R>(
    identity: &RouteIdentity,
    ctx: &AppContext,
    request: RawRequest,
    dispatch: impl FnOnce(RawRequest) -> R,
    refuse: impl FnOnce(Response) -> R,
) -> R {
    let Some(route) = head(identity) else {
        return namespace::with_request_harness(&identity.harness, || dispatch(request));
    };
    let command = request
        .command
        .strip_prefix("aft_")
        .unwrap_or(&request.command);
    let read_only = is_history_read(command);
    if command == "status" && admit(ctx, &identity.harness).require_named().is_err() {
        return namespace::with_request_harness(&identity.harness, || dispatch(request));
    }
    if request.session() != route.native.session {
        return refuse(Response::error(
            &request.id,
            "invalid_request",
            namespace::HISTORY_UNAVAILABLE,
        ));
    }
    let storage = ctx.storage_dir();
    let lease = if read_only {
        AgentHistory::for_alias(&storage, route.agent, false).map_err(EnterError::Unavailable)
    } else {
        let access = if command == "safety_purge" {
            Access::Purge
        } else {
            Access::Write
        };
        ctx.db()
            .ok_or_else(|| EnterError::Unavailable("missing aft.db".into()))
            .and_then(|db| AgentHistory::enter(&storage, &db, &route, access))
    };
    let lease = match lease {
        Ok(lease) => lease,
        Err(EnterError::Stale) => {
            return refuse(Response::error(
                &request.id,
                "undo_session_moved",
                namespace::STALE_WRITER,
            ));
        }
        Err(EnterError::Unavailable(detail)) => {
            crate::slog_warn!("could not open agent undo history: {detail}");
            return refuse(Response::error(
                &request.id,
                "undo_history_unavailable",
                namespace::HISTORY_UNAVAILABLE,
            ));
        }
    };
    lease.run(&route.native, read_only, || dispatch(request))
}

#[cfg(test)]
mod dispatch_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::Harness;
    use crate::path_identity::ProjectRootId;
    use crate::subc::{route_test_fixtures::route_identity_with_harness, BindTrust};
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn agent_history_does_not_admit_advertised_mutations_as_reads() {
        use subc_protocol::manifest::{ExecutionMode, ProviderRole};
        let manifest = super::super::super::manifest::build_manifest();
        let Some(ProviderRole::ToolProvider { tools, .. }) = manifest.provides.first() else {
            panic!("expected ToolProvider");
        };
        let mut checked = 0;
        for tool in tools
            .iter()
            .filter(|tool| tool.execution_mode == ExecutionMode::Mutating)
        {
            checked += 1;
            assert!(
                !is_history_read(&tool.name),
                "{} must not be admitted with read-only undo access",
                tool.name
            );
        }
        assert!(checked > 0);
    }

    #[test]
    fn agent_history_refuses_stale_writes_and_undo_but_admits_reads() {
        use aft_engine::test_bridge::bash_remote::registry_support::{
            insert_terminal_piped_task, publish_fixture_terminal,
        };

        let project = tempfile::tempdir().unwrap();
        let root = ProjectRootId::from_path(project.path()).unwrap();
        let storage = project.path().join("storage");
        std::fs::create_dir(&storage).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(storage.clone()),
                project_root: Some(project.path().to_owned()),
                ..Default::default()
            },
        );
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&storage.join("aft.db")).unwrap(),
        )));
        let route = |harness, native, epoch| {
            let mut identity =
                route_identity_with_harness(&root, native, BindTrust::FirstParty, harness);
            Arc::get_mut(&mut identity.0).unwrap().scope = Some(
                serde_json::from_value(json!({
                    "owner":{"kind":"reserved", "module_id":"prefrontal"}, "ref":"scope",
                    "scope_epoch":epoch, "kind":"head", "owner_authorized":true,
                    "attributes":{"agent_id":"agent"}
                }))
                .unwrap(),
            );
            identity
        };
        let old = route("pi", "session", 1u64);
        let new = route("opencode", "new", 2u64);
        let invoke_route = |route: &RouteIdentity, command| {
            let request = serde_json::from_value(json!({
                "id":"call", "command":command, "session_id":route.session,
            }))
            .unwrap();
            run(
                route,
                &ctx,
                request,
                |request| Response::success(request.id, json!({})),
                |refusal| refusal,
            )
        };
        assert!(invoke_route(&old, "write").success);
        assert!(invoke_route(&new, "edit_history").success);
        assert!(invoke_route(&old, "write").success);
        let equal = route("opencode", "another", 1u64);
        assert_eq!(
            invoke_route(&equal, "write").data["code"],
            "undo_session_moved"
        );
        assert!(invoke_route(&new, "write").success);
        let file = project.path().join("edit.txt");
        std::fs::write(&file, "content").unwrap();
        ctx.checkpoint()
            .lock()
            .set_storage_dir_for_harness(storage, Harness::Pi);
        let create = serde_json::from_value(json!({
            "id":"checkpoint", "command":"checkpoint", "session_id":"new",
        }))
        .unwrap();
        assert!(
            run(
                &new,
                &ctx,
                create,
                |request| {
                    ctx.checkpoint()
                        .lock()
                        .create_for_files(request.session(), "saved", vec![file])
                        .unwrap();
                    Response::success(request.id, json!({}))
                },
                |response| response,
            )
            .success
        );
        let invoke = |command| {
            let request = serde_json::from_value(
                json!({"id":"call","command":command,"session_id":old.session}),
            )
            .unwrap();
            run(
                &old,
                &ctx,
                request,
                |request| {
                    if command == "status" {
                        let status = ctx.build_status_snapshot_for_session(request.session());
                        assert_eq!(status["session"]["checkpoints"], 1);
                    }
                    Response::success(request.id, json!({}))
                },
                |refusal| refusal,
            )
        };
        for command in [
            "write",
            "undo",
            "checkpoint",
            "restore_checkpoint",
            "safety_purge",
            "new_unclassified_mutation",
        ] {
            let refusal = invoke(command);
            assert!(!refusal.success);
            assert_eq!(refusal.data["code"], "undo_session_moved");
        }
        for command in ["edit_history", "list_checkpoints", "status"] {
            assert!(invoke(command).success);
        }
        let request = serde_json::from_value(json!({
            "id":"generic", "command":"tool_call", "session_id":old.session,
            "name":"write", "arguments":{"path":"file.txt","content":"new"}
        }))
        .unwrap();
        let refusal = run_dispatch(&old, &ctx, request, &|_, _| {
            panic!("stale nested dispatch ran")
        });
        assert_eq!(refusal.data["code"], "undo_session_moved");

        let registry = ctx.bash_background();
        let (task_id, task) = insert_terminal_piped_task(registry, &project, "true", "", "", false);
        publish_fixture_terminal(registry, &task);
        let call = |command, params| {
            let request = serde_json::from_value(json!({
                "id":"completion", "command":command, "session_id":old.session, "params":params,
            }))
            .unwrap();
            run_dispatch(
                &old,
                &ctx,
                request,
                &|request, ctx| match request.command.as_str() {
                    "bash_drain_completions" => {
                        crate::commands::bash_drain_completions::handle(&request, ctx)
                    }
                    "bash_ack_completions" => {
                        crate::commands::bash_drain_completions::handle_ack(&request, ctx)
                    }
                    _ => panic!("unexpected dispatch: {}", request.command),
                },
            )
        };
        let drained = call("bash_drain_completions", json!({}));
        assert!(drained.success, "{drained:?}");
        assert_eq!(drained.data["bg_completions"][0]["task_id"], task_id);
        let acked = call("bash_ack_completions", json!({"task_ids":[task_id]}));
        assert!(acked.success, "{acked:?}");
        assert_eq!(acked.data["acked_task_ids"], json!([task_id]));
        assert_eq!(
            call("bash_drain_completions", json!({})).data["bg_completions"],
            json!([])
        );

        let returned = route("pi", "session", 3u64);
        assert!(invoke_route(&returned, "write").success);
        assert_eq!(
            invoke_route(&new, "undo").data["code"],
            "undo_session_moved"
        );

        let user = crate::subc_config::ApprovedUser::new(crate::config_resolve::ConfigTier {
            tier: "user".into(),
            source: "synthetic settings".into(),
            doc: r#"{"backup":{"enabled":false}}"#.into(),
        });
        crate::config_live::commit_daemon_history(&ctx, &user, false).unwrap();
        let held = AgentHistory::enter(
            &ctx.storage_dir(),
            &ctx.db().unwrap(),
            &head(&returned).unwrap(),
            Access::Write,
        )
        .unwrap();
        let off = json!({
            "code":"backups_disabled", "message":"Local history is off on this computer."
        });
        for route in [&new, &returned] {
            for command in [
                "undo",
                "undo_preview",
                "edit_history",
                "checkpoint",
                "checkpoint_paths",
                "restore_checkpoint",
                "list_checkpoints",
            ] {
                let request = serde_json::from_value(json!({
                    "id":"call", "command":command, "session_id":route.session,
                    "file":"../outside.txt", "files":["../outside.txt"], "name":"saved",
                }))
                .unwrap();
                let refusal = run_dispatch(route, &ctx, request, &|_, _| {
                    panic!("off {command} reached the command handler")
                });
                assert!(!refusal.success, "{command}");
                assert_eq!(refusal.data, off, "{command}");
            }
            for op in ["undo", "history", "checkpoint", "list", "restore"] {
                let arguments = json!({"op":op, "path":"../outside.txt", "name":"saved"});
                let preflight = crate::commands::history_access::off_refusal(
                    &ctx,
                    &route.harness,
                    "safety",
                    &arguments,
                    "catalog",
                )
                .expect("an off catalog operation is refused before queueing");
                assert_eq!(preflight.data, off, "{op}");
                let request = serde_json::from_value(json!({
                    "id":"catalog", "command":"tool_call", "session_id":route.session,
                    "name":"safety", "arguments":arguments,
                }))
                .unwrap();
                // The daemon selects history policy before the catalog tool translates its arguments.
                let refusal = crate::backup::boundary::with_history_admission(
                    admit(&ctx, &route.harness),
                    || {
                        run_dispatch(route, &ctx, request, &|_, _| {
                            panic!("off catalog safety:{op} reached the command handler")
                        })
                    },
                );
                assert!(!refusal.success, "{op}");
                assert_eq!(refusal.data["code"], off["code"], "{op}: {refusal:?}");
                assert_eq!(refusal.data["message"], off["message"], "{op}");
                assert_eq!(refusal.data["text"], off["message"], "{op}");
                assert!(refusal.data.get("asks").is_none(), "{op}");
            }
            assert!(invoke_route(route, "status").success);
        }
        drop(held);
        assert!(invoke_route(&returned, "write").success);
        assert!(invoke_route(&returned, "safety_purge").success);
    }

    #[test]
    fn agent_history_selects_only_daemon_stamped_head_routes() {
        let project = tempfile::tempdir().unwrap();
        let root = ProjectRootId::from_path(project.path()).unwrap();
        let trusted = json!({"kind":"reserved", "module_id":"prefrontal"});
        let direct = json!({"kind":"direct"});
        for (harness, kind, owner, authorized, agent, expected) in [
            (
                "pi",
                "head",
                &trusted,
                true,
                Some("agent-1"),
                Some("agent-1"),
            ),
            (
                "opencode",
                "head",
                &trusted,
                true,
                Some("agent-1"),
                Some("agent-1"),
            ),
            ("pi", "worker", &trusted, true, Some("agent-1"), None),
            ("pi", "ephemeral", &trusted, true, Some("agent-1"), None),
            ("mcp:test", "head", &trusted, true, Some("agent-1"), None),
            ("pi", "head", &trusted, false, Some("agent-1"), None),
            ("pi", "head", &direct, true, Some("agent-1"), None),
            ("pi", "head", &trusted, true, None, None),
        ] {
            let mut identity =
                route_identity_with_harness(&root, "native", BindTrust::FirstParty, harness);
            let data = Arc::get_mut(&mut identity.0).unwrap();
            data.scope = Some(
                serde_json::from_value(json!({
                    "owner": owner, "ref":"scope", "scope_epoch":17, "kind":kind,
                    "owner_authorized":authorized, "attributes":{"agent_id":agent}
                }))
                .unwrap(),
            );
            assert_eq!(
                head(&identity).map(|route| route.agent),
                expected,
                "{harness} {kind}"
            );
        }
        let standalone = route_identity_with_harness(&root, "native", BindTrust::FirstParty, "pi");
        assert!(head(&standalone).is_none());
    }
}
