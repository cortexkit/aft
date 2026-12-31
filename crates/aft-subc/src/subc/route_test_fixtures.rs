//! Route fixtures shared by the library and integration harnesses.

use super::*;
#[cfg(test)]
use crate::protocol::{BashCompletedFrame, BgTaskStatus};

#[cfg(test)]
pub fn completion_frame_with_session(task_id: &str, session_id: &str) -> PushFrame {
    PushFrame::BashCompleted(BashCompletedFrame {
        ingress_missed: None,
        launching_identity: None,
        changed_files: None,
        frame_type: "bash_completed",
        task_id: task_id.to_string(),
        session_id: session_id.to_string(),
        status: BgTaskStatus::Completed,
        exit_code: Some(0),
        command: format!("echo {task_id}"),
        display_command: None,
        output_preview: String::new(),
        bash_output_list_envelope: None,
        output_truncated: false,
        original_tokens: None,
        compressed_tokens: None,
        tokens_skipped: false,
        status_reason: None,
        remote_oom_kill: None,
        remote_result_warning: None,
        output_incomplete: false,
        live_descendants: Some(Vec::new()),
        live_descendants_omitted: 0,
        live_descendants_unavailable: None,
        live_descendants_summary: None,
    })
}

pub fn progress_routes(
    root: &ProjectRootId,
    count: u16,
) -> (
    HashMap<RouteChannel, RouteIdentity>,
    HashMap<ProjectRootId, HashSet<RouteChannel>>,
) {
    // Even routes sharing a session must not receive each other's output.
    let routes: HashMap<_, _> = (1..=count)
        .map(|channel| {
            let mut route =
                route_identity_with_harness(root, "same-session", BindTrust::FirstParty, "runner");
            Arc::get_mut(&mut route.0).unwrap().role = tool_provider::RouteRole::ToolProviderV1;
            (route_key(channel, 7), route)
        })
        .collect();
    let roots = HashMap::from([(root.clone(), routes.keys().copied().collect())]);
    (routes, roots)
}

pub fn route_identity(root: &ProjectRootId, session_id: &str) -> RouteIdentity {
    route_identity_with_trust(root, session_id, BindTrust::FirstParty)
}

#[cfg(test)]
pub(super) fn chat_route(
    root: &ProjectRootId,
    session: &str,
    kind: subc_protocol::scope::ScopeKind,
    personal: bool,
) -> RouteIdentity {
    use subc_protocol::scope::{ScopeAttributes, ScopeStamp};
    let module_id = if personal {
        "thalamus-harness"
    } else {
        "prefrontal"
    };
    let mut identity = route_identity(root, session);
    let data = Arc::get_mut(&mut identity.0).unwrap();
    data.role = tool_provider::RouteRole::ToolProviderV1;
    if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
        *principal_id = Some(format!("reserved:{module_id}"));
    }
    data.scope = Some(
        ScopeStamp::new(
            Principal::Reserved {
                module_id: module_id.into(),
            },
            session,
            1,
            kind,
        )
        .with_owner_authorized(true)
        .with_attributes(ScopeAttributes::new().with_personal(personal)),
    );
    identity.with_personal_permissions(personal)
}

pub fn route_identity_with_trust(
    root: &ProjectRootId,
    session_id: &str,
    trust: BindTrust,
) -> RouteIdentity {
    route_identity_with_harness(root, session_id, trust, "opencode")
}

pub fn route_identity_with_harness(
    root: &ProjectRootId,
    session_id: &str,
    trust: BindTrust,
    harness: &str,
) -> RouteIdentity {
    RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().to_path_buf(),
        harness: harness.to_string(),
        session: session_id.to_string(),
        role: tool_provider::RouteRole::Legacy,
        trust,
        spawn_principal: AuthenticatedPrincipal::RouteBind {
            trust: trust.sandbox_trust(),
            route_channel: 0,
            route_epoch: 0,
            project_root: root.as_path().to_path_buf(),
            harness: "opencode".to_string(),
            session_id: session_id.to_string(),
            principal_id: Some(match trust {
                BindTrust::FirstParty => "direct".to_string(),
                BindTrust::Untrusted => "unverified".to_string(),
            }),
        },
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::default(),
        run_scope: OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        scope: None,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }))
}
/// Stamp the workdir a fake daemon verified. Keep existing scope authority;
/// when a fixture has no scope, give it an ephemeral scope for a direct caller.
pub fn stamp_bind_workdir_for_test(
    bind: &mut serde_json::Value,
    workdir: impl AsRef<std::path::Path>,
) {
    if bind["target"]["kind"] != "tool_provider" {
        return;
    }
    if bind["scope"].is_null() {
        let session = bind["identity"]["session"].as_str().expect("bind session");
        bind["scope"] = serde_json::json!(subc_protocol::scope::ScopeStamp::new(
            subc_protocol::Principal::Direct,
            session,
            1,
            subc_protocol::scope::ScopeKind::Ephemeral,
        ));
    }
    bind["scope"]["workdir"] = serde_json::json!(workdir.as_ref());
}

/// Assign a stable fixture project ID after stamping its workdir. Fixtures
/// that serve project settings use this ID to match config.get to the bind.
pub fn stamp_bind_project_for_test(bind: &mut serde_json::Value) {
    let workdir = bind["scope"]["workdir"]
        .as_str()
        .expect("stamp the fixture workdir before its project ID");
    bind["scope"]["project_id"] = serde_json::json!(workdir);
}
