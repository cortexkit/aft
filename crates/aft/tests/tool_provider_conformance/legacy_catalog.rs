use super::*;

#[test]
pub(super) fn legacy_probe_arguments_match_pinned_catalogs() {
    let head: Value =
        serde_json::from_str(include_str!("../fixtures/tool_provider_catalog.json")).unwrap();
    let presets: Value = serde_json::from_str(include_str!(
        "../fixtures/tool_provider_catalog_presets.json"
    ))
    .unwrap();
    let probes = result_probes();
    for preset in ["head", "worker", "reader"] {
        let fixtures = if preset == "head" { &head } else { &presets };
        let fixture = fixtures
            .as_array()
            .unwrap()
            .iter()
            .find(|fixture| {
                fixture["request"]["preset"].as_str().unwrap_or("head") == preset
                    && fixture["powershell_available"] == true
            })
            .unwrap();
        for tool in fixture["reply"]["tools"].as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let (_, arguments) = probes
                .iter()
                .find(|(probe, _)| probe == name)
                .unwrap_or_else(|| panic!("no probe for {preset}/{name}"));
            assert_eq!(tool["result_format"], "tool-result/v1");
            let validator = jsonschema::validator_for(&tool["input_schema"]).unwrap();
            assert!(
                validator.is_valid(arguments),
                "invalid arguments for pinned {preset}/{name}: {arguments}"
            );
        }
    }
}

#[test]
fn legacy_baselines_cover_optional_powershell_catalog_shapes() {
    let head: Value =
        serde_json::from_str(include_str!("../fixtures/tool_provider_catalog.json")).unwrap();
    let presets: Value = serde_json::from_str(include_str!(
        "../fixtures/tool_provider_catalog_presets.json"
    ))
    .unwrap();
    for preset in ["head", "worker"] {
        for available in [false, true] {
            let fixtures = if preset == "head" { &head } else { &presets };
            let fixture = fixtures
                .as_array()
                .unwrap()
                .iter()
                .find(|fixture| {
                    fixture["request"]["preset"].as_str().unwrap_or("head") == preset
                        && fixture["powershell_available"] == available
                })
                .unwrap();
            let tools: BTreeSet<String> = fixture["reply"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(tools.contains("powershell"), available);
            let subject = Subject::new(Some(preset));
            *subject.project.lock().unwrap() = Some(PathBuf::from("/fixture/project"));
            *subject.served_tools.lock().unwrap() = Some(tools);
            let probes = subject.tool_result_v1_calls();
            let powershell = probes.iter().find(|(tool, _)| tool == "powershell");
            assert_eq!(powershell.is_some(), available);
            if let Some((tool, arguments)) = powershell {
                assert!(
                    subject.legacy_reply(tool, arguments).is_some(),
                    "{preset}: pwsh-present catalog has no matching pre-flip powershell baseline"
                );
            }
        }
    }
}
