use super::super::{access_grants, flow_read, AppContext, RawRequest, Response, RouteIdentity};
use crate::backup::namespace::{self, Access, AgentHistory, EnterError, HeadRoute, Namespace};
use crate::harness::Harness;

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
    if !access_grants::alfonso(stamp) || stamp.kind != subc_protocol::scope::ScopeKind::Head {
        return None;
    }
    let harness = identity.harness.parse::<Harness>().ok()?;
    if matches!(harness, Harness::Mcp { .. }) || !Namespace::is_bound_session(&identity.session) {
        return None;
    }
    let agent = stamp
        .attributes
        .agent_id
        .as_deref()
        .filter(|id| !id.is_empty())?;
    Some(HeadRoute {
        native: Namespace::native(&harness, &identity.session),
        agent,
        owner: access_grants::scope_key(identity).owner,
        scope_ref: &stamp.scope_ref,
        epoch: stamp.scope_epoch,
    })
}

fn writes_history(command: &str) -> Option<bool> {
    match command.strip_prefix("aft_").unwrap_or(command) {
        "undo" | "checkpoint" | "restore_checkpoint" | "safety_purge" | "snapshot"
        | "apply_patch" | "hashline_edit" | "write" | "delete_file" | "move_file"
        | "edit_symbol" | "edit_match" | "batch" | "move_symbol" | "extract_function"
        | "inline_symbol" | "ast_replace" | "lsp_rename" | "edit" | "patch" | "delete" | "move"
        | "safety" | "ast_grep_replace" | "hashline" => Some(true),
        "undo_preview" | "edit_history" | "list_checkpoints" | "checkpoint_paths"
        | "safety_purge_paths" | "status" => Some(false),
        _ => None,
    }
}

fn is_unrelated(command: &str) -> bool {
    matches!(
        command,
        "bash"
            | "powershell"
            | "bash_kill"
            | "bash_write"
            | "bash_status"
            | "bg_events"
            | "ping"
            | "version"
            | "echo"
            | "configure"
            | "cancel_request"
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

pub(in crate::subc) fn run<R>(
    identity: &RouteIdentity,
    ctx: &AppContext,
    request: RawRequest,
    dispatch: impl FnOnce(RawRequest) -> R,
    refuse: impl FnOnce(Response) -> R,
) -> R {
    let Some(route) = head(identity).filter(|_| !is_unrelated(&request.command)) else {
        return namespace::with_request_harness(&identity.harness, || dispatch(request));
    };
    let access = match request
        .command
        .strip_prefix("aft_")
        .unwrap_or(&request.command)
    {
        "safety_purge" => Access::Purge,
        command if writes_history(command) == Some(false) => Access::Read,
        _ => Access::Write,
    };
    if request.session() != route.native.session {
        return refuse(Response::error(
            &request.id,
            "invalid_request",
            namespace::HISTORY_UNAVAILABLE,
        ));
    }
    let storage = ctx.storage_dir();
    let lease = if access == Access::Read {
        AgentHistory::for_alias(&storage, route.agent, false).map_err(EnterError::Unavailable)
    } else {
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
    lease.run(&route.native, access == Access::Read, || dispatch(request))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_identity::ProjectRootId;
    use crate::subc::{route_test_fixtures::route_identity_with_harness, BindTrust};
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn agent_history_classifies_all_advertised_mutating_tools() {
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
                writes_history(&tool.name).is_some() || is_unrelated(&tool.name),
                "classify undo history access for {}",
                tool.name
            );
        }
        assert!(checked > 0);
    }

    #[test]
    fn agent_history_refuses_stale_writes_and_undo_but_admits_reads() {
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
        let old = route("pi", "old", 1u64);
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
            let request =
                serde_json::from_value(json!({"id":"call","command":command,"session_id":"old"}))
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
            "id":"generic", "command":"tool_call", "session_id":"old",
            "name":"write", "arguments":{"path":"file.txt","content":"new"}
        }))
        .unwrap();
        let refusal = run_dispatch(&old, &ctx, request, &|_, _| {
            panic!("stale nested dispatch ran")
        });
        assert_eq!(refusal.data["code"], "undo_session_moved");
        let returned = route("pi", "old", 3u64);
        assert!(invoke_route(&returned, "write").success);
        assert_eq!(
            invoke_route(&new, "undo").data["code"],
            "undo_session_moved"
        );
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
