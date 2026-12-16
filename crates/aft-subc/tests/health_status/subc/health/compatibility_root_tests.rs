use super::*;

#[test]
fn frame_loop_control_uses_filled_root_when_scope_workdir_is_absent() {
    let stamp = subc_protocol::scope::ScopeStamp::new(
        subc_protocol::Principal::Direct,
        "frame-root",
        1,
        subc_protocol::scope::ScopeKind::Head,
    );
    for (scope, expected) in [
        (None, "/legacy-root"),
        (Some(stamp.clone()), "/legacy-root"),
        (
            Some(stamp.with_workdir(Some("/stamped-root".into()))),
            "/stamped-root",
        ),
    ] {
        let body = serde_json::json!({
            "op":"route.bind", "route_channel":7, "epoch":1,
            "target":{"kind":"tool_provider", "module_id":"aft"},
            "identity":{"harness":"opencode", "session":"frame-root", "project_root":"/legacy-root"},
            "scope":scope,
        });
        let request: subc_protocol::session::ModuleControlRequest =
            serde_json::from_value(body.clone()).unwrap();
        let frame = subc_protocol::Frame::build(
            subc_protocol::FrameType::Request,
            subc_protocol::Flags::new(false, subc_protocol::Priority::Passive, false),
            0,
            0,
            42,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let metrics = DispatchPathMetrics::new();
        metrics.mark_frame_loop_control(&request, &frame);
        assert_eq!(metrics.frame_operation.lock().unwrap().root, expected);
    }
}
