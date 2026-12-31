use super::*;

#[test]
fn runner_notices_configure_warning_targets_personal_session() {
    use crate::protocol::ConfigureWarningsFrame;
    use crate::subc::{
        push, route_test_fixtures::chat_route, test_support::test_root, DispatchPathMetrics,
    };

    const SESSION: &str = "configure-warning-personal-chat";
    install(PathBuf::from("unused-test-notice-connection"));
    let capture = test_endpoint::capture(SESSION, false);
    let (_dir, root) = test_root("configure-warning-route");
    let mut route = chat_route(&root, SESSION, ScopeKind::Head, true);
    let identity = Arc::get_mut(&mut route.0).unwrap();
    identity.harness = "opencode2".into();
    let AuthenticatedPrincipal::RouteBind { harness, .. } = &mut identity.spawn_principal else {
        panic!("expected a stamped chat route");
    };
    *harness = "opencode2".into();
    let (selector, _) = route_notice_scope(route.scope.as_ref().unwrap());
    let channel = crate::subc::route_key(7, 1);
    let routes = HashMap::from([(channel, route)]);
    let metrics = DispatchPathMetrics::new();
    let mut warning = ConfigureWarningsFrame::new(
        root.as_path().display().to_string(),
        vec![
            json!({"kind":"legacy_project_config_ignored", "hint":"Move the file to .cortexkit/aft.jsonc."}),
        ],
    );
    warning.session_id = Some(SESSION.into());
    push::process_reliable_push_frame(
        &metrics,
        &routes,
        root,
        PushFrame::ConfigureWarnings(warning),
    );

    let notice = capture
        .receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("chat warning notice");
    assert_eq!(notice.harness, "opencode2");
    assert_eq!(notice.session, SESSION);
    assert_eq!(notice.scope, Some(selector));
    assert_eq!(notice.request["method"], "session.send");
    assert_eq!(notice.request["params"]["notice"], true);
    assert!(notice.request["params"]["prompt"]
        .as_str()
        .is_some_and(|text| text.contains("Move the file to .cortexkit/aft.jsonc.")));
}
