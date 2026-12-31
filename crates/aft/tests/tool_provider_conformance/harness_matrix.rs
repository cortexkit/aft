//! Catalogs per project and harness across rebinds and a module restart.

use super::*;

async fn publish_project_config(process: &Process, project: &Path) {
    let wire = &process.wire;
    let change = wire
        .service
        .lock()
        .unwrap()
        .settings_changed(Some(project.to_string_lossy().into_owned()));
    wire.send(&change).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while wire.service.lock().unwrap().settings_pending() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("module did not accept the changed project view");
}

async fn bind_catalog_route(
    process: &Process,
    project: &Path,
    harness: &str,
    session: &str,
) -> Result<Route, HarnessError> {
    let principal = if harness == "opencode" {
        "reserved:thalamus-harness"
    } else {
        "reserved:broca"
    };
    bind_route_stamped(
        process,
        project,
        harness,
        session,
        Some(BTreeMap::from([("tool-provider".into(), "v1".into())])),
        &RouteStamp {
            principal: principal.into(),
            scope: None,
        },
    )
    .await
}

#[tokio::test]
async fn real_module_project_harness_matrix_rebind_and_restart_identity() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(state.join("config/cortexkit")).unwrap();
    std::fs::write(state.join("config/cortexkit/aft.jsonc"), serde_json::to_vec(&json!({"disabled_tools": [], "harnesses": {"runner": {"disabled_tools": ["aft_outline"]}, "opencode": {"disabled_tools": ["aft_search"]}}})).unwrap()).unwrap();
    let process = Subject::head().spawn(&state).await.unwrap();
    let p1 = state.join("project");
    let p2 = state.join("project2");
    std::fs::create_dir_all(p2.join(".cortexkit")).unwrap();
    let project_config = |disabled: Vec<&str>| {
        serde_json::to_vec(&json!({"disabled_tools": disabled, "indexes": {"callgraph": false, "trigram": false, "semantic": false}})).unwrap()
    };
    std::fs::write(p1.join(".cortexkit/aft.jsonc"), project_config(vec![])).unwrap();
    std::fs::write(
        p2.join(".cortexkit/aft.jsonc"),
        project_config(vec!["aft_inspect"]),
    )
    .unwrap();
    let fixtures: Value =
        serde_json::from_str(include_str!("../fixtures/tool_provider_catalog.json")).unwrap();
    let platform = catalog_platform::CatalogPlatform::native();
    let check_reply = |fixture: &str, reply: &Value| {
        let available = reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "powershell");
        let name = format!("{fixture}{}", if available { "_pwsh" } else { "_no_pwsh" });
        let linux = &fixtures
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
            .unwrap()["reply"];
        let expected = platform.expected(&name, linux);
        assert!(
            serde_json::to_vec(reply).unwrap() == serde_json::to_vec(&expected).unwrap(),
            "{}/{name} full bytes differ: {}",
            std::env::consts::OS,
            legacy_mismatch_diagnostic(&expected, reply).unwrap_or_else(|| "member order".into())
        );
    };
    let request = json!({"system_text":{"preset":"broca","params":{"worker":false}}});
    // Runner routes never apply `disabled_tools`, so every runner catalog
    // lists all tools whatever the user, harness and project files disable.
    let all_tools = "all_tools_worker_false";
    let mut routes = vec![];
    for (root, harness, fixture) in [
        (&p1, "runner", all_tools),
        (&p1, "opencode", "p1_opencode"),
        (&p2, "runner", all_tools),
        (&p2, "opencode", "p2_opencode"),
    ] {
        let route = bind_catalog_route(&process, root, harness, fixture)
            .await
            .unwrap();
        let reply = catalog_reply(&route, request.clone()).await;
        check_reply(fixture, &reply);
        routes.push((route, reply));
    }
    std::fs::write(
        p1.join(".cortexkit/aft.jsonc"),
        project_config(vec!["aft_zoom"]),
    )
    .unwrap();
    for (route, reply) in &routes {
        assert_eq!(&catalog_reply(route, request.clone()).await, reply);
    }
    publish_project_config(&process, &p1).await;
    for (harness, fixture) in [("runner", all_tools), ("opencode", "p1_opencode_rebound")] {
        let route = bind_catalog_route(&process, &p1, harness, fixture)
            .await
            .unwrap();
        let reply = catalog_reply(&route, request.clone()).await;
        check_reply(fixture, &reply);
    }
    for (route, reply) in &routes {
        assert_eq!(&catalog_reply(route, request.clone()).await, reply);
    }
    std::fs::write(p1.join(".cortexkit/aft.jsonc"), project_config(vec![])).unwrap();
    publish_project_config(&process, &p1).await;
    let restored = bind_route(&process, &p1, "runner", "restored")
        .await
        .unwrap();
    assert_eq!(catalog_reply(&restored, request.clone()).await, routes[0].1);
    drop(routes);
    drop(restored);
    drop(process);
    let restarted = Subject::head().restart(&state).await.unwrap();
    std::fs::write(p1.join(".cortexkit/aft.jsonc"), project_config(vec![])).unwrap();
    let route = bind_route(&restarted, &p1, "runner", "restart")
        .await
        .unwrap();
    let reply = catalog_reply(&route, request).await;
    check_reply(all_tools, &reply);
    assert!(
        bind_route(&restarted, &p1, "not-a-harness", "unsupported-harness")
            .await
            .is_err()
    );
    // A tool-provider version AFT does not serve refuses the bind and names
    // the versions it does serve, instead of falling back to a legacy route.
    let refused = bind_route_declaring(
        &restarted,
        &p1,
        "runner",
        "unsupported-version",
        Some(BTreeMap::from([("tool-provider".into(), "v2".into())])),
    )
    .await
    .err()
    .expect("an unserved tool-provider version refuses the bind")
    .to_string();
    assert!(
        refused.contains("unsupported_role_version") && refused.contains("[\"v1\"]"),
        "{refused}"
    );
}
