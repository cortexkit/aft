use super::*;
use crate::subc::route_test_fixtures::chat_route;
use subc_protocol::scope::ScopeKind;

fn assert_current_words(label: &str, text: &str, bare_tools: bool) {
    for word in text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_') {
        assert!(
            !matches!(word, "filePath" | "toFile"),
            "{label} advertises retired argument {word}"
        );
        assert!(
            !bare_tools
                || !(word.starts_with("aft_")
                    || matches!(word, "apply_patch" | "ast_grep_search" | "ast_grep_replace")),
            "{label} advertises retired tool name {word}"
        );
    }
}

#[test]
fn published_catalogs_and_system_text_use_current_vocabulary() {
    let (_dir, root) = test_support::test_root("catalog-vocabulary");
    let ctx = test_support::test_ctx();
    for (surface, harness, kind, preset, personal, witness) in [
        ("head", "broca", ScopeKind::Head, "head", false, "patch"),
        (
            "worker",
            "broca",
            ScopeKind::Worker,
            "worker",
            false,
            "bash_watch",
        ),
        ("reader", "broca", ScopeKind::Head, "reader", false, "read"),
        (
            "personal OpenCode",
            "opencode",
            ScopeKind::Head,
            "head",
            true,
            "read",
        ),
        ("personal Pi", "pi", ScopeKind::Head, "head", true, "read"),
        (
            "MCP",
            "mcp:claude-code",
            ScopeKind::Head,
            "head",
            false,
            "ast_search",
        ),
    ] {
        let mut identity = chat_route(&root, surface, kind, personal);
        let route = Arc::get_mut(&mut identity.0).unwrap();
        route.harness = harness.into();
        let mut request = json!({"system_text": {"preset": preset}});
        if harness.starts_with("mcp:") {
            // Without a catalog preset, Claude Code gets search and analysis
            // tools, not replacements for its own file or shell tools.
            route.trust = BindTrust::Untrusted;
        } else {
            request["preset"] = json!(preset);
        }
        let answer = remote_policy::catalog(request, &identity, &ctx)
            .unwrap_or_else(|error| panic!("{surface}: {error:?}"));
        for field in ["tools", "system_text"] {
            assert!(
                !answer[field]
                    .to_string()
                    .contains(aft_tools::commands::health_digest::HEALTH_DIGEST_OPERATION),
                "{surface} {field} advertises the management-only health digest"
            );
        }
        let tools: Vec<CatalogTool> = serde_json::from_value(answer["tools"].clone()).unwrap();
        assert!(
            tools.iter().any(|tool| tool.name == witness),
            "{surface} lacks {witness}"
        );
        if harness.starts_with("mcp:") {
            assert!(!tools.iter().any(|tool| tool.name == "read"));
        }
        if personal {
            assert!(
                tools.iter().any(|tool| {
                    tool.name == "read"
                        && tool
                            .capabilities
                            .iter()
                            .any(|tag| tag == "aft:stands_in.read/v1")
                }),
                "{surface} lacks the personal read replacement"
            );
        }
        // Check the served schemas and provider-authored text, not aliases used
        // as input or arbitrary data carried by a reply.
        for tool in &tools {
            let label = format!("{surface}/{}", tool.name);
            assert_current_words(&label, &tool.name, true);
            assert_current_words(&label, &tool.input_schema.to_string(), false);
            if let Some(description) = &tool.description {
                assert_current_words(&label, description, true);
            }
        }
        let text = answer["system_text"]["text"].as_str().expect("system text");
        assert!(!text.trim().is_empty(), "{surface} lacks system text");
        assert_current_words(surface, text, true);
        for name in answer["system_text"]["tool_names"].as_array().unwrap() {
            assert_current_words(surface, name.as_str().unwrap(), true);
        }
    }
}
