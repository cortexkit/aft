use aft::subc::manifest::build_manifest;
use cortexkit_role_tool_provider::catalog::ToolVersion;
use cortexkit_role_tool_provider_conformance::{MinorVersionProbe, ToolVersionFixture};
use serde_json::{json, Value};
use subc_protocol::manifest::ProviderRole;

pub(super) const CASES: [&str; 5] = [
    "tool_versions_older_minor_accepted",
    "tool_versions_newer_minor_argument_refused",
    "tool_versions_different_major_refused",
    "tool_versions_malformed_pin_refused",
    "tool_versions_shipped_tp1_admitted",
];

pub(super) fn fixture() -> ToolVersionFixture {
    // Keep the older argument contract even if the current read schema changes.
    let older = serde_json::from_str(include_str!("read_v1_0_schema.json")).unwrap();
    let mut newer = build_manifest()
        .provides
        .into_iter()
        .find_map(|role| match role {
            ProviderRole::ToolProvider { tools, .. } => tools
                .into_iter()
                .find(|tool| tool.name == "read")
                .map(|tool| tool.schema),
            _ => None,
        })
        .expect("the manifest advertises read");
    newer["properties"]["futureArgument"] = json!({"type":"boolean"});
    ToolVersionFixture {
        tool: "read".into(),
        older: MinorVersionProbe {
            version: ToolVersion::new(1, 0, 0),
            input_schema: older,
            arguments: json!({"filePath":".cortexkit/aft.jsonc"}),
        },
        newer: MinorVersionProbe {
            // Far above any real minor version, so `read` can move on.
            version: ToolVersion::new(1, 1000, 0),
            input_schema: newer,
            arguments: json!({"path":".cortexkit/aft.jsonc", "futureArgument":true}),
        },
        shipped_tp1: "tp1:read:ebd897cd5eb17d7ab3eaa037fafc9798cee370be1ea1309275d36cf99cca3b98:1"
            .into(),
        argument_refusal_code: "invalid_request".into(),
    }
}

#[test]
fn registry_manifest_lock_fixture_equalities_and_independent_declaration() {
    let inventory = include_str!("../fixtures/tool_provider_conformance.json");
    assert_eq!(
        inventory,
        include_str!("../../../aft-index/tests/fixtures/tool_provider_conformance.json")
    );
    let fixtures: Value = serde_json::from_str(inventory).unwrap();
    let manifest: toml::Value = toml::from_str(include_str!("../../Cargo.toml")).unwrap();
    let lock: toml::Value = toml::from_str(include_str!("../../../../Cargo.lock")).unwrap();
    for artifact in fixtures["registry_artifacts"].as_array().unwrap() {
        let name = artifact["name"].as_str().unwrap();
        let section = if artifact["dependency_kind"] == "normal" {
            "dependencies"
        } else {
            "dev-dependencies"
        };
        assert_eq!(
            manifest[section][name].as_str().unwrap(),
            format!("={}", artifact["version"].as_str().unwrap())
        );
        let package = lock["package"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"].as_str() == Some(name))
            .unwrap();
        for field in ["version", "source", "checksum"] {
            assert_eq!(
                package[field].as_str().unwrap(),
                artifact[field].as_str().unwrap()
            );
        }
        assert!(!artifact.as_object().unwrap().contains_key("sha"));
    }
    assert_eq!(
        fixtures["slice_a"]["declaration"]["majors"][0]["ops"],
        json!(["role.describe", "tool.catalog", "tool.call"])
    );
    assert_eq!(
        fixtures["slice_b"]["declaration"]["majors"][0]["ops"],
        json!([
            "role.describe",
            "tool.catalog",
            "tool.views",
            "tool.call",
            "tool.withdraw",
            "tool.yield",
            "tool.stop_session",
            "late_results",
            "late_results.ack"
        ])
    );
}

#[cfg(feature = "test-hooks")]
#[tokio::test]
async fn versioned_catalog_passes_all_five_version_cases() {
    use cortexkit_role_tool_provider_conformance::{run_suite, CaseOutcome};

    let mut subject = super::Subject::new(Some("reader"));
    subject.versioned = true;
    subject.catalog_only = true;
    let work = tempfile::tempdir().unwrap();
    let report = run_suite(&subject, &work.path().join("run")).await.unwrap();
    for case in CASES {
        assert_eq!(report.outcome(case), Some(&CaseOutcome::Passed), "{case}");
        eprintln!("{case}: PASS");
    }
}
