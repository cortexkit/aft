use super::*;
use crate::subc::{route_key, test_support, ProjectRootId};

fn route(root: &ProjectRootId, index: u16, scope: u16) -> RouteIdentity {
    let mut identity = test_support::route_identity(root, &format!("session-{index}"));
    Arc::get_mut(&mut identity.0).unwrap().scope = Some(
        serde_json::from_value(serde_json::json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal"},
            "ref": format!("run:{scope}"), "scope_epoch": 1,
            "kind": "ephemeral", "owner_authorized": true
        }))
        .unwrap(),
    );
    identity
}

#[test]
fn scope_routes_steady_frames_do_not_rebuild_the_routed_key_set() {
    let (_dir, root) = test_support::test_root("scope-route-key-count");
    let mut routes: HashMap<_, _> = (1..=60)
        .map(|i| (route_key(i, 1), route(&root, i, i)))
        .collect();
    let mut routed = RoutedScopes::default();
    let reference = |routes: &HashMap<_, RouteIdentity>| -> HashSet<_> {
        routes
            .values()
            .filter_map(|route| route.scope.as_ref())
            .map(stamp_key)
            .collect()
    };
    routed.update(&routes);
    assert_eq!(*routed.keys, reference(&routes));
    assert_eq!((routed.rebuilds, routed.key_builds), (1, 60));

    const FRAMES: usize = 100;
    let before = routed.key_builds;
    let previous = reference(&routes);
    let mut old_key_builds = 0;
    for _ in 0..FRAMES {
        // Without the identity cache, every unchanged frame rebuilds the set.
        let rebuilt: HashSet<_> = routes
            .values()
            .filter_map(|route| route.scope.as_ref())
            .map(|stamp| {
                old_key_builds += 1;
                stamp_key(stamp)
            })
            .collect();
        assert_eq!(rebuilt, previous);
        routed.update(&routes);
    }
    assert_eq!(routed.rebuilds, 1);
    assert_eq!(*routed.keys, previous);
    let key_builds = routed.key_builds - before;
    assert_eq!(key_builds, 0);
    eprintln!("{FRAMES} steady frames with 60 scoped routes: key builds {old_key_builds} -> {key_builds}; set rebuilds {FRAMES} -> 0");

    routes.insert(route_key(61, 1), route(&root, 61, 61));
    routed.update(&routes);
    routed.update(&routes);
    assert_eq!(routed.rebuilds, 2);
    assert_eq!(*routed.keys, reference(&routes));

    routes.insert(route_key(61, 1), route(&root, 61, 60));
    routed.update(&routes);
    assert_eq!(routed.rebuilds, 3);
    assert_eq!(*routed.keys, reference(&routes));

    routes.remove(&route_key(60, 1));
    routed.update(&routes);
    routed.update(&routes);
    assert_eq!(routed.rebuilds, 4);
    assert_eq!(*routed.keys, reference(&routes));

    for i in [62, 63] {
        routes.insert(route_key(i, 1), route(&root, i, 62));
    }
    routed.update(&routes);
    assert_eq!(*routed.keys, reference(&routes));
    assert_eq!(routed.rebuilds, 5);
}
