use super::*;

pub fn route_identity(root: &ProjectRootId, session_id: &str) -> RouteIdentity {
    route_identity_with_trust(root, session_id, BindTrust::FirstParty)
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

pub fn completion_task(frame: &PushFrame) -> Option<&str> {
    match frame {
        PushFrame::BashCompleted(completion) => Some(completion.task_id.as_str()),
        _ => None,
    }
}

pub fn push_frame_task_id(frame: &Frame) -> Option<String> {
    let body: serde_json::Value = serde_json::from_slice(&frame.body).expect("push body");
    body.get("task_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}
