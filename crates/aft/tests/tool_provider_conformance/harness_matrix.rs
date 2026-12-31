//! Catalogs across project binds and module restarts with a new user view.

use super::*;

fn write_user_config(state: &Path, opencode_disabled: &[&str]) {
    let config = state.join("config/cortexkit");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("aft.jsonc"),
        json!({
            "disabled_tools": [],
            "harnesses": {
                "runner": {"disabled_tools": ["aft_outline"]},
                "opencode": {"disabled_tools": opencode_disabled},
            },
        })
        .to_string(),
    )
    .unwrap();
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
    write_user_config(&state, &["aft_search"]);
    let process = Subject::head().spawn(&state).await.unwrap();
    let p1 = state.join("project");
    let p2 = state.join("project2");
    for project in [&p1, &p2] {
        std::fs::create_dir_all(project.join(".cortexkit")).unwrap();
        std::fs::write(
            project.join(".cortexkit/aft.jsonc"),
            r#"{"indexes":{"callgraph":false,"trigram":false,"semantic":false}}"#,
        )
        .unwrap();
    }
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
    // Runner routes never apply disabled_tools. OpenCode uses the same user
    // view for both projects until the service starts a new module.
    let all_tools = "all_tools_worker_false";
    let mut routes = vec![];
    for (root, harness, session, fixture) in [
        (&p1, "runner", "p1-runner", all_tools),
        (&p1, "opencode", "p1-opencode", "p1_opencode"),
        (&p2, "runner", "p2-runner", all_tools),
        (&p2, "opencode", "p2-opencode", "p1_opencode"),
    ] {
        let route = bind_catalog_route(&process, root, harness, session)
            .await
            .unwrap();
        let reply = catalog_reply(&route, request.clone()).await;
        check_reply(fixture, &reply);
        routes.push((route, reply));
    }
    write_user_config(&state, &["aft_search", "aft_inspect"]);
    for (harness, session, fixture) in [
        ("runner", "runner-rebind", all_tools),
        ("opencode", "opencode-rebind", "p1_opencode"),
    ] {
        let route = bind_catalog_route(&process, &p1, harness, session)
            .await
            .unwrap();
        let reply = catalog_reply(&route, request.clone()).await;
        check_reply(fixture, &reply);
    }
    for (route, reply) in &routes {
        assert_eq!(&catalog_reply(route, request.clone()).await, reply);
    }
    drop(routes);
    drop(process);

    let process = Subject::head().restart(&state).await.unwrap();
    let route = bind_catalog_route(&process, &p2, "opencode", "p2-after-restart")
        .await
        .unwrap();
    check_reply("p2_opencode", &catalog_reply(&route, request.clone()).await);
    drop(route);
    drop(process);

    write_user_config(&state, &["aft_search", "aft_zoom"]);
    let process = Subject::head().restart(&state).await.unwrap();
    let route = bind_catalog_route(&process, &p1, "opencode", "p1-after-restart")
        .await
        .unwrap();
    check_reply(
        "p1_opencode_rebound",
        &catalog_reply(&route, request.clone()).await,
    );
    drop(route);
    drop(process);

    write_user_config(&state, &["aft_search"]);
    let restarted = Subject::head().restart(&state).await.unwrap();
    let restored = bind_catalog_route(&restarted, &p1, "opencode", "restored")
        .await
        .unwrap();
    check_reply(
        "p1_opencode",
        &catalog_reply(&restored, request.clone()).await,
    );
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
