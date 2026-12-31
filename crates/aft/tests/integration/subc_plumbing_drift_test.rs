//! Management operations stay outside agent-facing catalogs and tool calls.

use aft::subc::{
    base_tool_definition_names_for_test, is_tool_call_admitted_for_test, manifest::build_manifest,
};
use subc_protocol::manifest::ProviderRole;

const MANAGEMENT_OPERATIONS: &[&str] = &["health.digest", "memory.census"];

#[test]
fn management_operations_stay_out_of_schema_derived_agent_surfaces() {
    let manifest = build_manifest();
    let tools = manifest
        .provides
        .iter()
        .find_map(|role| match role {
            ProviderRole::ToolProvider { tools, .. } => Some(tools),
            _ => None,
        })
        .expect("agent tool manifest");
    let management = manifest
        .provides
        .iter()
        .find_map(|role| match role {
            ProviderRole::ManagementSurface { operations, .. } => Some(operations),
            _ => None,
        })
        .expect("management surface");
    for operation in MANAGEMENT_OPERATIONS {
        assert!(
            !base_tool_definition_names_for_test().any(|name| name == *operation),
            "management operation {operation:?} must not have a tool definition"
        );
        assert!(
            tools.iter().all(|tool| tool.name != *operation),
            "management operation {operation:?} must not enter the agent manifest"
        );
        assert!(
            management.iter().any(|entry| entry.name == *operation),
            "management operation {operation:?} must be advertised for management calls"
        );
        assert!(
            !is_tool_call_admitted_for_test(operation),
            "management operation {operation:?} must not pass the tool-provider route gate"
        );
    }
}
