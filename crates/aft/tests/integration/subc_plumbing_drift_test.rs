//! Management operations stay outside agent-facing catalogs and tool calls.

use aft::subc::is_tool_call_admitted_for_test;

const MANAGEMENT_OPERATIONS: &[&str] = &["health.digest", "memory.census"];

#[test]
fn management_operations_stay_out_of_schema_derived_agent_surfaces() {
    let schema: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(include_str!("../../../aft-subc/src/subc_tool_schemas.json"))
            .expect("embedded subc tool schema artifact");
    for operation in MANAGEMENT_OPERATIONS {
        assert!(
            !schema.contains_key(*operation),
            "management operation {operation:?} must not enter the schema-derived agent manifest"
        );
        assert!(
            !is_tool_call_admitted_for_test(operation),
            "management operation {operation:?} must not pass the tool-provider route gate"
        );
    }

    let manifest_source = include_str!("../../../aft-subc/src/subc/manifest.rs");
    assert!(manifest_source.contains("ProviderRole::ManagementSurface"));
    assert!(manifest_source.contains("HEALTH_DIGEST_OPERATION.to_string()"));
    assert!(manifest_source.contains("MEMORY_CENSUS_OPERATION.to_string()"));
}
