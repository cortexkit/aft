//! Route epoch validation and policy updates for installed routes.

use super::test_support::*;
use super::*;
use aft_engine::test_bridge::display_data::AppContextTestExt as _;

/// The table above proves `trust_for_principal` maps correctly, and the
/// test above proves the `fed:` harness override wins — but neither
/// exercises the ordinary path, so an implementation that ignored the
/// principal entirely for non-fed harnesses would satisfy both. Pin the
/// delegation itself: on a normal harness the verdict must still come from
/// the principal, in both directions.
#[test]
fn worker_only_route_refresh_policy_tracks_installed_scopes_and_standing_roots() {
    let (_dir, root) = test_root("worker-refresh-policy");
    let ctx = test_ctx();
    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let mut routes = HashMap::new();
    let mut root_channels = HashMap::new();
    let scoped = |kind: &str| {
        let mut route = test_support::route_identity(&root, "refresh-policy");
        Arc::get_mut(&mut route.0).unwrap().scope = Some(
            serde_json::from_value(json!({
                "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
                "ref": kind, "scope_epoch": 1, "kind": kind, "owner_authorized": true
            }))
            .unwrap(),
        );
        route
    };
    let worker = route_key(51, 1);
    let head = route_key(52, 1);
    insert_route_channel(&mut routes, &mut root_channels, worker, scoped("worker"));
    sync_bg_live_delivery_sessions(&executor, &routes, Some(&root), None);
    assert!(!ctx.background_callgraph_refresh_allowed());
    insert_route_channel(&mut routes, &mut root_channels, head, scoped("head"));
    sync_bg_live_delivery_sessions(&executor, &routes, Some(&root), None);
    assert!(ctx.background_callgraph_refresh_allowed());
    remove_route_channel(&mut routes, &mut root_channels, head);
    sync_bg_live_delivery_sessions(&executor, &routes, Some(&root), None);
    assert!(!ctx.background_callgraph_refresh_allowed());

    ctx.set_standing_artifact_exempt(true);
    assert!(ctx.background_callgraph_refresh_allowed());
    ctx.set_standing_artifact_exempt(false);
    assert!(!ctx.background_callgraph_refresh_allowed());
    insert_route_channel(
        &mut routes,
        &mut root_channels,
        head,
        test_support::route_identity(&root, "unscoped"),
    );
    sync_bg_live_delivery_sessions(&executor, &routes, Some(&root), None);
    assert!(ctx.background_callgraph_refresh_allowed());
    remove_route_channel(&mut routes, &mut root_channels, worker);
    remove_route_channel(&mut routes, &mut root_channels, head);
    sync_bg_live_delivery_sessions(&executor, &routes, Some(&root), None);
    assert!(ctx.background_callgraph_refresh_allowed());
}

/// Installed routes drive semantic admission: an OpenCode route opens its
/// root until the session's last route on it is removed, and a runner
/// (sidekick) route never opens one.
#[test]
fn installed_interactive_routes_open_their_root_until_the_last_one_leaves() {
    use crate::semantic_admission::{admission, SemanticAdmission};
    let (_opened_dir, opened) = test_root("semantic-opened-route");
    let (_sidekick_dir, sidekick) = test_root("semantic-sidekick-route");
    let mut routes = HashMap::new();
    let mut root_channels = HashMap::new();
    let first = route_key(41, 1);
    let second = route_key(42, 1);
    let runner = route_key(43, 1);
    insert_route_channel(
        &mut routes,
        &mut root_channels,
        first,
        test_support::route_identity(&opened, "ses_semantic_route"),
    );
    insert_route_channel(
        &mut routes,
        &mut root_channels,
        second,
        test_support::route_identity(&opened, "ses_semantic_route"),
    );
    insert_route_channel(
        &mut routes,
        &mut root_channels,
        runner,
        test_support::route_identity_with_harness(
            &sidekick,
            "alfonso:sidekick-route",
            BindTrust::FirstParty,
            "runner",
        ),
    );
    assert_eq!(
        admission(opened.as_path(), &[]),
        SemanticAdmission::InteractiveSession
    );
    assert_eq!(
        admission(sidekick.as_path(), &[]),
        SemanticAdmission::NotOpened
    );

    remove_route_channel(&mut routes, &mut root_channels, first);
    assert_eq!(
        admission(opened.as_path(), &[]),
        SemanticAdmission::InteractiveSession,
        "the session still has a route on the root"
    );
    remove_route_channel(&mut routes, &mut root_channels, second);
    assert_eq!(
        admission(opened.as_path(), &[]),
        SemanticAdmission::NotOpened,
        "the session's last route on the root is gone"
    );
    remove_route_channel(&mut routes, &mut root_channels, runner);
}

#[test]
fn ingress_epoch_validation_rejects_reclaimed_requests_and_drops_other_stale_epochs() {
    let installed = HashMap::from([(7, 9)]);
    let mut reclaimed = ReclaimedRoutes::default();
    reclaimed.insert(route_key(8, 1));
    for ty in [
        FrameType::Request,
        FrameType::Response,
        FrameType::Error,
        FrameType::Push,
        FrameType::Cancel,
        FrameType::Goodbye,
    ] {
        let body = if ty.is_pure_header() {
            Vec::new()
        } else {
            br#"{}"#.to_vec()
        };
        let stale = Frame::build(ty, control_flags(), 7, 8, 41, body).unwrap();
        assert!(
            !ingress_route_should_be_processed(&installed, &reclaimed, &stale),
            "{ty:?}"
        );
    }

    let reclaimed_request = Frame::build(
        FrameType::Request,
        control_flags(),
        8,
        1,
        42,
        br#"{}"#.to_vec(),
    )
    .unwrap();
    assert!(ingress_route_should_be_processed(
        &installed,
        &reclaimed,
        &reclaimed_request
    ));

    let never_installed = Frame::build(
        FrameType::Request,
        control_flags(),
        9,
        1,
        43,
        br#"{}"#.to_vec(),
    )
    .unwrap();
    assert!(!ingress_route_should_be_processed(
        &installed,
        &reclaimed,
        &never_installed
    ));

    let current = Frame::build(
        FrameType::Request,
        control_flags(),
        7,
        9,
        43,
        br#"{}"#.to_vec(),
    )
    .unwrap();
    let control = Frame::build(FrameType::Ping, control_flags(), 0, 0, 44, Vec::new()).unwrap();
    assert!(ingress_route_should_be_processed(
        &installed, &reclaimed, &current
    ));
    assert!(ingress_route_should_be_processed(
        &installed, &reclaimed, &control
    ));
    assert_eq!(installed, HashMap::from([(7, 9)]));
}
