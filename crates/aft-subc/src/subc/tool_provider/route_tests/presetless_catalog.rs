use super::*;

fn route(root: &ProjectRootId, harness: &str, kind: &str) -> RouteIdentity {
    let mut identity = test_support::route_identity(root, "presetless-catalog");
    let data = Arc::get_mut(&mut identity.0).unwrap();
    data.harness = harness.into();
    data.role = RouteRole::ToolProviderV1;
    data.scope = Some(stamp(kind));
    identity
}

fn arguments_for(name: &str) -> Value {
    match name {
        "bash" | "powershell" => json!({"command":"echo sample", "description":"Sample"}),
        "read" => json!({"path":"file.txt"}),
        "write" => json!({"path":"file.txt", "content":"sample"}),
        "edit" => json!({"path":"src/lib.rs", "symbol":"sample", "content":"fn sample() {}"}),
        "patch" => json!({"patchText":"*** Begin Patch\n*** End Patch"}),
        "grep" => json!({"pattern":"sample"}),
        "glob" => json!({"pattern":"*.rs"}),
        "search" => json!({"query":"sample"}),
        "outline" => json!({"target":"src/lib.rs"}),
        "zoom" => json!({"batch":[{"target":"src/lib.rs","symbols":"sample"}]}),
        "inspect" | "conflicts" => json!({}),
        "callgraph" => json!({"op":"call_tree", "path":"src/lib.rs", "symbol":"sample"}),
        "ast_search" => json!({"pattern":"sample()", "lang":"rust"}),
        "ast_replace" => json!({"pattern":"sample()", "rewrite":"example()", "lang":"rust"}),
        "delete" => json!({"files":["file.txt"]}),
        "move" => json!({"path":"file.txt", "destination":"moved.txt"}),
        "safety" => json!({"op":"list"}),
        "bash_status" | "bash_watch" | "bash_kill" => json!({"taskId":"bash-sample"}),
        "bash_write" => json!({"taskId":"bash-sample", "input":"sample"}),
        _ => panic!("supply fixture arguments for {name}"),
    }
}

#[tokio::test]
async fn presetless_claude_code_mcp_and_managed_claude_code_get_different_tools() {
    let (_dir, root) = test_support::test_root("mcp-host-catalog");
    let ctx = test_support::test_ctx();
    let mut mcp = route(&root, "mcp:claude-code", "head");
    Arc::get_mut(&mut mcp.0).unwrap().trust = BindTrust::Untrusted;
    let managed = route(&root, "claude-code", "head");
    let mut other_mcp = route(&root, "mcp:another-host", "head");
    Arc::get_mut(&mut other_mcp.0).unwrap().trust = BindTrust::Untrusted;
    let metrics = Arc::new(DispatchPathMetrics::new());

    let small = remote_policy::catalog(json!({}), &mcp, &ctx).unwrap();
    let names = |answer: &Value| -> std::collections::BTreeSet<String> {
        answer["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names(&small),
        [
            "search",
            "outline",
            "zoom",
            "callgraph",
            "inspect",
            "ast_search",
            "ast_replace"
        ]
        .map(str::to_owned)
        .into_iter()
        .collect()
    );
    let full = remote_policy::catalog(json!({}), &managed, &ctx).unwrap();
    assert!(names(&full).contains("bash"));
    assert!(names(&full).contains("read"));
    let other = remote_policy::catalog(json!({}), &other_mcp, &ctx).unwrap();
    assert_eq!(names(&other), names(&full));
    let named = remote_policy::catalog(json!({"preset":"head"}), &mcp, &ctx).unwrap();
    assert_eq!(names(&named), names(&full));
    assert_ne!(small["catalog_digest"], named["catalog_digest"]);

    let read = json!({"name":"read", "arguments":{"path":"file.txt"}});
    let refusal = exchange_with_actor(read.clone(), mcp.clone(), ctx.clone(), &metrics, |_, _| {
        panic!("a tool outside the host catalog must not dispatch")
    })
    .await;
    assert_eq!(refusal.header.ty, FrameType::Error);
    assert_eq!(error_body(&refusal), errors::unknown_tool("read"));

    let mut named_read = read.clone();
    named_read["preset"] = json!("head");
    for (identity, body) in [
        (mcp, named_read),
        (managed, read.clone()),
        (other_mcp, read),
    ] {
        let reply = exchange_with_actor(body, identity, ctx.clone(), &metrics, |request, _| {
            assert_eq!(request.command, "read");
            Response::success(request.id, json!({}))
        })
        .await;
        assert_eq!(
            reply.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
    }
}

#[test]
fn presetless_catalog_tools_admit_calls_with_the_listed_pins() {
    let (_dir, root) = test_support::test_root("presetless-parity");
    let ctx = test_support::test_ctx();
    for (harness, kind, expected) in [
        ("runner", "head", CallerRole::Head),
        ("runner", "worker", CallerRole::Worker),
        ("mcp:claude-code", "head", CallerRole::Head),
    ] {
        let identity = route(&root, harness, kind);
        let answer = remote_policy::catalog(json!({}), &identity, &ctx).unwrap();
        let tools = answer["tools"].as_array().unwrap();
        assert!(!tools.is_empty());
        assert_eq!(
            tools.iter().any(|tool| tool["name"] == "bash_watch"),
            expected.is_worker()
        );
        for value in tools {
            let tool: CatalogTool = serde_json::from_value(value.clone()).unwrap();
            let mut call = cortexkit_role_tool_provider::call::ToolCallRequest::new(
                &tool.name,
                arguments_for(&tool.name),
            );
            call.schema_pin = Some(tool.schema_pin().encode().unwrap());
            assert_eq!(
                versions::admit_routed_call(&call, &identity, 41, None)
                    .unwrap_or_else(|error| panic!("{harness} {kind} {}: {error:?}", tool.name)),
                expected,
            );
        }
    }
}

#[test]
fn personal_subagent_gets_the_main_catalog_and_role_under_each_preset() {
    use crate::subc::route_test_fixtures::chat_route;
    use subc_protocol::scope::ScopeKind;

    let (_dir, root) = test_support::test_root("personal-presets");
    let ctx = test_support::test_ctx();
    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let main = chat_route(&root, "main", ScopeKind::Head, true);
    let child = chat_route(&root, "child", ScopeKind::Worker, true);
    let worker = chat_route(&root, "worker", ScopeKind::Worker, false);
    let parent_catalog = remote_policy::catalog(json!({"preset":"head"}), &main, &ctx).unwrap();
    let worker_catalog = remote_policy::catalog(json!({}), &worker, &ctx).unwrap();
    assert!(worker_catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "bash_watch"));
    assert!(!parent_catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "bash_watch"));
    for preset in [None, Some("head"), Some("worker")] {
        let request = preset.map_or_else(|| json!({}), |preset| json!({"preset":preset}));
        let catalog = remote_policy::catalog(request, &child, &ctx).unwrap();
        assert_eq!(catalog["tools"], parent_catalog["tools"]);
        let tool: CatalogTool = serde_json::from_value(
            catalog["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == "read")
                .expect("personal read")
                .clone(),
        )
        .unwrap();
        let mut call =
            cortexkit_role_tool_provider::call::ToolCallRequest::new("read", arguments_for("read"));
        call.preset = preset.map(str::to_owned);
        call.schema_pin = Some(tool.schema_pin().encode().unwrap());
        let sent = versions::route_call(&mut call, &executor, &child, None).unwrap();
        let role = versions::admit_routed_call(&call, &child, 1, sent.as_deref()).unwrap();
        assert_eq!(role, CallerRole::Head);
        assert!(!role.has_bash_watch());
    }
    assert_eq!(child.scope.as_ref().unwrap().kind, ScopeKind::Worker);
    let parent_text = remote_policy::catalog(
        json!({"preset":"head","system_text":{"preset":"head"}}),
        &main,
        &ctx,
    )
    .unwrap();
    let child_text = remote_policy::catalog(
        json!({"preset":"worker","system_text":{"preset":"worker"}}),
        &child,
        &ctx,
    )
    .unwrap();
    assert_eq!(child_text, parent_text);
    let call =
        cortexkit_role_tool_provider::call::ToolCallRequest::new("read", arguments_for("read"));
    assert_eq!(
        versions::admit_routed_call(&call, &worker, 1, None).unwrap(),
        CallerRole::Worker
    );
}
