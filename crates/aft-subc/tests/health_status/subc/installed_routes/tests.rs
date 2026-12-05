use crate::subc::test_support::{route_identity, test_root};
use aft_base::fleet_status::FleetStatusClient;
use aft_subc::testing::{
    health_status::remove_route_channel, installed_routes::insert_route_channel, route_key,
};
use std::collections::HashMap;

#[test]
fn status_kv_tracks_installed_routes_and_channel_replacement() {
    let (_dir, root) = test_root("status-kv-routes");
    let session = "status-kv:installed/runner";
    let other = "status-kv:replacement/runner";
    let mut routes = HashMap::new();
    let mut roots = HashMap::new();
    let first = route_key(51, 1);
    let second = route_key(52, 1);
    insert_route_channel(
        &mut routes,
        &mut roots,
        first,
        route_identity(&root, session),
    );
    insert_route_channel(
        &mut routes,
        &mut roots,
        second,
        route_identity(&root, session),
    );
    let client = FleetStatusClient::dial_channel(4).0;
    client.publish(root.as_path(), "opencode", session, "[AFT E0 W0 | T1]");
    assert_eq!(
        aft_engine::test_bridge::display_data::late_result_bus::status::test_value(session)
            .unwrap()["segment"],
        "[AFT E0 W0 | T1]"
    );
    remove_route_channel(&mut routes, &mut roots, first);
    assert!(
        aft_engine::test_bridge::display_data::late_result_bus::status::test_value(session)
            .is_some()
    );
    insert_route_channel(
        &mut routes,
        &mut roots,
        second,
        route_identity(&root, other),
    );
    assert!(
        aft_engine::test_bridge::display_data::late_result_bus::status::test_value(session)
            .is_none(),
        "replacement ends the last old-session route"
    );
    assert!(
        aft_engine::test_bridge::display_data::late_result_bus::status::test_value(other).is_none(),
        "a bound route alone does not publish a segment"
    );
    client.publish(root.as_path(), "opencode", session, "late completion");
    assert!(
        aft_engine::test_bridge::display_data::late_result_bus::status::test_value(session)
            .is_none()
    );
    client.publish(root.as_path(), "opencode", other, "[AFT E1 W0 | T2]");
    assert!(
        aft_engine::test_bridge::display_data::late_result_bus::status::test_value(other).is_some()
    );
    remove_route_channel(&mut routes, &mut roots, second);
    assert!(
        aft_engine::test_bridge::display_data::late_result_bus::status::test_value(other).is_none()
    );
}
