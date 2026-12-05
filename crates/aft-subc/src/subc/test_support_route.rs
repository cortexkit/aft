//! Route and app fixtures shared by the library and views harnesses.

use crate::subc::{
    tool_provider, AppContext, AuthenticatedPrincipal, BindTrust, Flags, PrincipalTrust, Priority,
    ProjectRootId, RequestFrameMeta, RouteIdentity, RouteIdentityData, PROTOCOL_VERSION,
};
use std::sync::{atomic::AtomicBool, Arc, OnceLock};

pub(crate) use crate::subc::consent_fixtures::test_root;

/// Frame metadata for a tracked request in tests that never write its frame.
pub(crate) fn test_request_meta() -> RequestFrameMeta {
    RequestFrameMeta {
        ver: PROTOCOL_VERSION,
        flags: Flags::new(false, Priority::Interactive, false),
        deadline: None,
    }
}

pub(crate) fn test_ctx() -> Arc<AppContext> {
    Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    ))
}

pub(crate) fn route_identity(root: &ProjectRootId, session_id: &str) -> RouteIdentity {
    route_identity_with_trust(root, session_id, BindTrust::FirstParty)
}

pub(crate) fn route_identity_with_trust(
    root: &ProjectRootId,
    session_id: &str,
    trust: BindTrust,
) -> RouteIdentity {
    route_identity_with_harness(root, session_id, trust, "opencode")
}

pub(crate) fn route_identity_with_harness(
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
            trust: match trust {
                BindTrust::FirstParty => PrincipalTrust::FirstParty,
                BindTrust::Untrusted => PrincipalTrust::Untrusted,
            },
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
