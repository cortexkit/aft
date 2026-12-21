use super::super::{access_grants, flow_read, AppContext, RawRequest, Response, RouteIdentity};
use crate::backup::namespace::{self, AgentHistory, EnterError, HeadRoute, Namespace};
use crate::harness::Harness;

fn head(identity: &RouteIdentity) -> Option<HeadRoute<'_>> {
    if flow_read::is_head_read_route(identity) {
        return None;
    }
    let stamp = identity.scope.as_ref()?;
    if !access_grants::alfonso(stamp) || stamp.kind != subc_protocol::scope::ScopeKind::Head {
        return None;
    }
    let harness = identity.harness.parse::<Harness>().ok()?;
    if matches!(harness, Harness::Mcp { .. }) {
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
        epoch: stamp.scope_epoch,
    })
}

fn enter(
    ctx: &AppContext,
    identity: &RouteIdentity,
    route: &HeadRoute<'_>,
    write: bool,
) -> Result<AgentHistory, EnterError> {
    let db = ctx
        .db()
        .ok_or_else(|| EnterError::Unavailable("missing aft.db".into()))?;
    let project = crate::path_identity::project_scope_key(&identity.project_root);
    AgentHistory::enter(&ctx.storage_dir(), &db, route, &project, write)
}

pub(in crate::subc) fn observe_bind(identity: &RouteIdentity, ctx: &AppContext) {
    if let Some(route) = head(identity) {
        AgentHistory::observe_bind(&ctx.storage_dir(), &route);
    }
}

pub(in crate::subc) fn bind(identity: &RouteIdentity, ctx: &AppContext) {
    if let Some(route) = head(identity) {
        if let Err(error) = enter(ctx, identity, &route, false) {
            crate::slog_warn!("could not bind undo history: {error:?}");
        }
    }
}

fn writes_history(command: &str) -> Option<bool> {
    match command {
        "undo" | "checkpoint" | "restore_checkpoint" | "safety_purge" | "snapshot"
        | "apply_patch" | "hashline_edit" | "write" | "delete_file" | "move_file"
        | "edit_symbol" | "edit_match" | "batch" | "move_symbol" | "extract_function"
        | "inline_symbol" | "ast_replace" | "lsp_rename" => Some(true),
        "undo_preview" | "edit_history" | "list_checkpoints" | "checkpoint_paths"
        | "safety_purge_paths" => Some(false),
        _ => None,
    }
}

pub(in crate::subc) fn run<R>(
    identity: &RouteIdentity,
    ctx: &AppContext,
    request: RawRequest,
    dispatch: impl FnOnce(RawRequest) -> R,
    refuse: impl FnOnce(Response) -> R,
) -> R {
    let Some((route, write)) = head(identity).zip(writes_history(&request.command)) else {
        return namespace::with_request_harness(&identity.harness, || dispatch(request));
    };
    let _lease = match enter(ctx, identity, &route, write) {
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
    namespace::with_agent_request(&identity.session, route.agent, || dispatch(request))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_identity::ProjectRootId;
    use crate::subc::{route_test_fixtures::route_identity_with_harness, BindTrust};
    use serde_json::json;
    use std::sync::Arc;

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
        bind(&old, &ctx);
        observe_bind(&new, &ctx);
        let invoke = |command| {
            let request =
                serde_json::from_value(json!({"id":"call","command":command,"session_id":"old"}))
                    .unwrap();
            run(
                &old,
                &ctx,
                request,
                |request| Response::success(request.id, json!({})),
                |refusal| refusal,
            )
        };
        for command in [
            "write",
            "undo",
            "checkpoint",
            "restore_checkpoint",
            "safety_purge",
        ] {
            let refusal = invoke(command);
            assert!(!refusal.success);
            assert_eq!(refusal.data["code"], "undo_session_moved");
        }
        for command in ["edit_history", "list_checkpoints"] {
            assert!(invoke(command).success);
        }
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
