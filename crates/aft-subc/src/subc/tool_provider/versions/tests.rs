use super::*;
use cortexkit_role_tool_provider::catalog::schema_digest;

// Local and remote bash digests from the catalogs before and after description
// became required. The old local digest comes from df341f683a's catalog golden.
const BASH_V1_LOCAL: &str = "da852fe71bf96fc7597ea7236d99a23f311dbd1d32f6ef026259c7140a70fc0a";
const BASH_V2_LOCAL: &str = "c0483a7bcb53cbe7b3779c216e2eb7b238a6d6348254d98b46ac985decccc9b0";
const BASH_V2_REMOTE: &str = "b1b9c46c6f578a6ac0c77a012009ac52df08218edf3bb96814a661a08f185629";

fn head_tool(name: &str) -> &'static ServedTool {
    served_tools(CatalogPreset::Head)
        .iter()
        .find(|tool| tool.catalog.name == name)
        .unwrap()
}

fn read_tool() -> &'static CatalogTool {
    &served_tools(CatalogPreset::Worker)
        .iter()
        .find(|tool| tool.catalog.name == "read")
        .unwrap()
        .catalog
}

fn admit(call: &ToolCallRequest) -> Result<CallerRole, ErrorBody> {
    super::super::admit(call, None, &[], true, "session", true)
}

#[test]
fn catalog_publication_switch_controls_the_wire_version_and_digest() {
    let render = || super::super::catalog(json!({"preset":"reader"}), &[], false).unwrap();
    let default = render();
    let _legacy = legacy_catalog();
    let legacy = render();
    let published = default["tools"].as_array().unwrap();
    assert!(!published.is_empty());
    for tool in published {
        if PUBLISH_TOOL_VERSIONS {
            assert_eq!(
                tool["version"],
                version(tool["name"].as_str().unwrap()).to_string()
            );
        } else {
            assert!(tool.get("version").is_none());
        }
    }
    assert_eq!(
        default["catalog_digest"] != legacy["catalog_digest"],
        PUBLISH_TOOL_VERSIONS
    );
}

#[test]
fn outline_minor_bump_keeps_major_one_pins_live() {
    let tool = &served_tools(CatalogPreset::Worker)
        .iter()
        .find(|tool| tool.catalog.name == "outline")
        .unwrap()
        .catalog;
    assert_eq!(tool.version, Some(ToolVersion::new(1, 2, 0)));
    let current = tool.schema_pin().encode().unwrap();
    assert!(current.ends_with(":1"), "{current}");

    // A live session can carry the schema digest it received before the minor
    // bump. Same-major admission uses the current schema without remapping the pin.
    let previous = ToolMajorPin::new("outline", "0".repeat(64), 1)
        .encode()
        .unwrap();
    let mut call = ToolCallRequest::new("outline", json!({"target":"src/main.rs"}));
    call.schema_pin = Some(previous);
    assert_eq!(admit(&call).unwrap(), CallerRole::Head);
}

#[test]
fn catalog_majors_do_not_exceed_the_shipped_majors() {
    // Raising a tool's major refuses every running session that still holds
    // the old pin until its next run, so a raise needs a planned release
    // window agreed with the maintainers and runners that re-pin sessions.
    // Active runs keep their tool pins until the next run.
    let shipped: BTreeMap<String, u64> =
        serde_json::from_str(include_str!("../shipped_majors.json")).unwrap();
    for tool in current_pin_tools() {
        let previous = shipped
            .get(&tool.name)
            .unwrap_or_else(|| panic!("{} has no recorded initial major", tool.name));
        let current = tool.version.unwrap().major;
        assert!(
            current <= *previous,
            "{} increased from major {previous} to {current}; plan a runner re-pin window first",
            tool.name
        );
    }
}

/// A person's masking module can only hide a secret in a result when the tool
/// accepts `replace`. When a tool refuses it, the runner treats the module as
/// unavailable, and a person who chose to let results through in that case
/// (`on_unavailable: pass`) gets the full secret sent to the model. So every
/// served tool, in every preset and schema variant, accepts all three operations.
#[test]
fn every_served_tool_variant_accepts_replace_from_a_result_hook() {
    let mut checked = std::collections::BTreeSet::new();
    for tool in current_pin_tools() {
        assert_eq!(
            tool.effective_result_ops(),
            cortexkit_role_tool_provider::catalog::RESULT_OPS_ALL,
            "{}",
            tool.name
        );
        checked.insert(tool.name.as_str());
    }
    assert!(checked.contains("read") && checked.contains("bash"));
    assert_eq!(checked.len(), VERSIONS.len());
}

fn bash_call(schema_pin: Option<String>, arguments: Value) -> ToolCallRequest {
    let mut call = ToolCallRequest::new("bash", arguments);
    call.preset = Some("head".into());
    call.schema_pin = schema_pin;
    call
}

#[test]
fn bash_admission_refuses_old_major_with_or_without_description() {
    let pin = format!("tp2:bash:{BASH_V1_LOCAL}:1");
    for arguments in [
        json!({"command":"printf old-bash"}),
        json!({"command":"printf old-bash","description":"Print the bash marker"}),
    ] {
        let call = bash_call(Some(pin.clone()), arguments);
        assert_eq!(admit(&call).unwrap_err().code, "tool_major_changed");
    }
}

#[test]
fn previous_bash_major_one_pins_are_refused_even_without_the_removed_argument() {
    for digest in [BASH_V2_LOCAL, BASH_V2_REMOTE] {
        let pin = format!("tp2:bash:{digest}:1");
        let call = bash_call(Some(pin), json!({"command":"printf existing-session"}));
        assert_eq!(admit(&call).unwrap_err().code, "tool_major_changed");
    }
}

#[test]
fn bash_admission_maps_legacy_pins_to_their_old_major_and_refuses_them() {
    for (digest, semantics) in [
        (BASH_V1_LOCAL, 2),
        (BASH_V1_LOCAL, 3),
        (BASH_V2_LOCAL, 3),
        (BASH_V2_REMOTE, 3),
    ] {
        let pin = format!("tp1:bash:{digest}:{semantics}");
        let call = bash_call(Some(pin), json!({"command":"printf old-bash"}));
        assert_eq!(admit(&call).unwrap_err().code, "tool_major_changed");
    }
}

#[test]
fn bash_admission_only_relaxes_the_advertised_description_requirement() {
    let served = head_tool("bash");
    for tool in [&served.catalog, served.with_runon.as_ref().unwrap()] {
        assert_eq!(tool.version, Some(ToolVersion::new(3, 3, 0)));
        assert_eq!(
            tool.input_schema["required"],
            json!(["command", "description"])
        );
    }
    let pin = served.catalog.schema_pin().encode().unwrap();
    for pin in [None, Some(pin)] {
        let good = bash_call(pin.clone(), json!({"command":"printf current-bash"}));
        assert_eq!(admit(&good).unwrap(), CallerRole::Head);
        for (arguments, field) in [
            (json!({}), "arguments"),
            (
                json!({"command":"printf current-bash","description":42}),
                "description",
            ),
        ] {
            let bad = bash_call(pin.clone(), arguments);
            let refusal = admit(&bad).unwrap_err();
            assert_eq!(refusal.code, "invalid_request");
            assert_eq!(refusal.detail, Some(json!({"field":field})));
        }
    }
}

#[test]
fn bash_and_powershell_refuse_the_removed_sandbox_argument_like_other_unknown_arguments() {
    for name in ["bash", "powershell"] {
        let pin = head_tool(name).catalog.schema_pin().encode().unwrap();
        let mut call = ToolCallRequest::new(name, json!({"command":"echo", "sandbox":"host"}));
        call.schema_pin = Some(pin);
        let error = admit(&call).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(error.detail, Some(json!({"field":"sandbox"})));
        assert!(error
            .message
            .starts_with("Argument \"sandbox\" is not in the served schema."));
    }
}

#[test]
fn bash_admission_refuses_the_briefly_served_major_two_pin() {
    let current = head_tool("bash").catalog.schema_pin().encode().unwrap();
    for digest in [BASH_V2_LOCAL, BASH_V2_REMOTE] {
        let sent = format!("tp2:bash:{digest}:2");
        let call = bash_call(Some(sent.clone()), json!({"command":"printf old-bash"}));
        let refusal = admit(&call).unwrap_err();
        assert_eq!(refusal.code, "tool_major_changed");
        assert_eq!(refusal.message, "this tool changed incompatibly");
        assert_eq!(
            refusal.detail,
            Some(json!({"tool":"bash","expected":sent,"current":current}))
        );
    }
}

#[test]
fn search_minor_bump_keeps_major_one_pins_live() {
    let tool = &served_tools(CatalogPreset::Worker)
        .iter()
        .find(|tool| tool.catalog.name == "search")
        .unwrap()
        .catalog;
    assert_eq!(tool.version, Some(ToolVersion::new(1, 4, 0)));
    let previous = ToolMajorPin::new("search", "0".repeat(64), 1)
        .encode()
        .unwrap();
    let mut call = ToolCallRequest::new("search", json!({"query":"load_config","path":"src"}));
    call.schema_pin = Some(previous);
    assert_eq!(admit(&call).unwrap(), CallerRole::Head);
}

#[test]
fn bash_status_minor_bump_keeps_the_previous_schema_pins_live() {
    let tool = &head_tool("bash_status").catalog;
    let old_digest = "d6a69ca626fb7e4e733a2e253e23deec542462ec598c417265f2846303c16f1c";
    assert_ne!(tool.schema_digest, old_digest);
    assert_eq!(tool.version, Some(ToolVersion::new(1, 1, 0)));
    for previous in [
        ToolMajorPin::new("bash_status", old_digest, 1)
            .encode()
            .unwrap(),
        SchemaPin::new("bash_status", old_digest, 1)
            .encode()
            .unwrap(),
    ] {
        let mut call = ToolCallRequest::new("bash_status", json!({"taskId":"bash-running"}));
        call.schema_pin = Some(previous);
        assert_eq!(admit(&call).unwrap(), CallerRole::Head);
    }
}

#[test]
fn tp2_same_major_uses_the_current_schema_and_existing_argument_refusals() {
    let current = read_tool();
    let mut newer = current.input_schema.clone();
    newer["properties"]["futureArgument"] = json!({"type":"boolean"});
    let digest = schema_digest(&newer).unwrap();
    assert_ne!(digest, current.schema_digest);
    let pin = ToolMajorPin::new("read", digest, 1).encode().unwrap();
    let mut call = ToolCallRequest::new("read", json!({"path":"src/main.rs"}));
    call.schema_pin = Some(pin);
    assert_eq!(admit(&call).unwrap(), CallerRole::Head);

    call.arguments["futureArgument"] = json!(true);
    let error = admit(&call).unwrap_err();
    assert_eq!(error.code, "invalid_request");
    assert!(error
        .message
        .starts_with("Argument \"futureArgument\" is not in the served schema."));
    assert_eq!(error.detail, Some(json!({"field":"futureArgument"})));

    // This version's own catalog doesn't have it either, so a call made from
    // that one sent it by mistake.
    call.schema_pin = Some(
        ToolMajorPin::new("read", &current.schema_digest, 1)
            .encode()
            .unwrap(),
    );
    assert_eq!(admit(&call).unwrap(), CallerRole::Head);
}

#[test]
fn tp2_major_refusal_has_the_crates_message_and_exact_pins() {
    let current = read_tool();
    let pin = ToolMajorPin::new("read", &current.schema_digest, 2)
        .encode()
        .unwrap();
    let mut call = ToolCallRequest::new("read", json!({"path":"src/main.rs"}));
    call.schema_pin = Some(pin.clone());
    let error = admit(&call).unwrap_err();
    assert_eq!(error.code, "tool_major_changed");
    assert_eq!(error.message, "this tool changed incompatibly");
    assert_eq!(
        error.detail,
        Some(
            json!({"tool":"read", "expected":pin, "current":current.schema_pin().encode().unwrap()})
        )
    );
}

#[test]
fn an_aliased_major_refusal_names_the_wire_tool_and_pins() {
    let tool = &served_tools(CatalogPreset::Head)
        .iter()
        .find(|tool| tool.catalog.name == "outline")
        .unwrap()
        .catalog;
    let sent = ToolMajorPin::new("aft_outline", &tool.schema_digest, 2)
        .encode()
        .unwrap();
    let mut call = ToolCallRequest::new("aft_outline", json!({"target":"src/main.rs"}));
    call.schema_pin = Some(sent.clone());
    let original = super::super::route_head_call_name(&mut call, None);
    assert_eq!(original.as_deref(), Some(sent.as_str()));
    let error = routed::wire_refusal(admit(&call).unwrap_err(), original.as_deref());
    let expected_current = ToolMajorPin::new("aft_outline", &tool.schema_digest, 1)
        .encode()
        .unwrap();
    assert_eq!(
        error.detail,
        Some(json!({"tool":"aft_outline", "expected":sent, "current":expected_current}))
    );
    assert_eq!(record_pin(original, call.schema_pin).unwrap(), sent);
}

#[test]
fn unmapped_tp1_preserves_both_legacy_refusal_bodies() {
    let tool = &served_tools(CatalogPreset::Head)
        .iter()
        .find(|tool| tool.catalog.name == "bash")
        .unwrap()
        .catalog;
    // The old schema refusal used the validation schema, which adds `runon`.
    let remote = &served_tools(CatalogPreset::Worker)
        .iter()
        .find(|tool| tool.catalog.name == "bash")
        .unwrap()
        .with_runon
        .as_ref()
        .unwrap()
        .schema_digest;
    assert_ne!(&tool.schema_digest, remote);
    let unknown_digest = "0".repeat(64);
    for (digest, expected) in [
        (&tool.schema_digest, r#"{"code":"tool_semantics_changed","message":"semantics pin is stale","detail":{"tool":"bash","expected":99,"current":3}}"#.to_owned()),
        (&unknown_digest, format!(r#"{{"code":"tool_schema_changed","message":"schema pin is stale","detail":{{"tool":"bash","expected":"{unknown_digest}","current":"{remote}"}}}}"#)),
    ] {
        let mut call = ToolCallRequest::new("bash", json!({"command":"echo"}));
        call.schema_pin = Some(SchemaPin::new("bash", digest, 99).encode().unwrap());
        let body = serde_json::to_value(admit(&call).unwrap_err()).unwrap();
        assert_eq!(body.to_string(), expected);
    }
}

#[test]
fn every_served_legacy_variant_and_permanent_view_is_in_the_history() {
    let head = &super::super::RUNNER_HEAD_TOOLS;
    let mut names = std::collections::BTreeSet::new();
    for tool in CatalogPreset::ALL
        .into_iter()
        .flat_map(served_tools)
        .chain([&head.hashline_edit, &head.bash_watch])
    {
        for variant in [
            Some(&tool.catalog),
            tool.with_runon.as_ref(),
            tool.with_ref.as_ref(),
            tool.with_local_secrets[0].as_ref(),
            tool.with_local_secrets[1].as_ref(),
            tool.without_escape.as_ref().map(|(local, _)| local),
            tool.without_escape
                .as_ref()
                .and_then(|(_, remote)| remote.as_ref()),
            tool.without_escape_local_secrets[0].as_ref(),
            tool.without_escape_local_secrets[1].as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            names.insert(variant.name.as_str());
            let pin = SchemaPin::new(&variant.name, &variant.schema_digest, variant.semantics)
                .encode()
                .unwrap();
            // These history entries also back views of calls made with the
            // short-lived bash major 2, even though new calls use major 3.
            let major = if variant.name == "bash"
                && matches!(
                    variant.schema_digest.as_str(),
                    BASH_V2_LOCAL | BASH_V2_REMOTE
                ) {
                2
            } else {
                variant.version.unwrap().major
            };
            let recorded = if variant.name == "patch" {
                legacy_admission_major(&pin)
            } else {
                shipped_major(&pin)
            };
            assert_eq!(recorded, Some(major), "{pin}");
        }
    }
    assert_eq!(names, VERSIONS.iter().map(|(name, _)| *name).collect());
    for pin in crate::subc::tool_views::legacy_pins() {
        assert!(legacy_admission_major(pin).is_some(), "{pin}");
    }
    for digest in [BASH_V2_LOCAL, BASH_V2_REMOTE] {
        assert_eq!(shipped_major(&format!("tp1:bash:{digest}:3")), Some(2));
    }
    for key in SHIPPED.schema_pins.keys() {
        let tool = SchemaPin::parse(key).unwrap().tool;
        assert!(
            names.contains(tool.as_str()) || matches!(tool.as_str(), "status" | "apply_patch"),
            "{key}"
        );
    }
}

#[derive(serde::Deserialize, serde::Serialize, PartialEq)]
pub(super) struct DefinitionPin {
    schema_digest: String,
    text_hash: String,
    version: [u64; 3],
}

#[test]
fn tool_definition_changes_require_a_version_bump() {
    use super::super::super::tool_definitions::{base_names, definition_fingerprints};

    let names: std::collections::BTreeSet<_> =
        base_names().chain(std::iter::once("bash_watch")).collect();
    assert_eq!(names, VERSIONS.iter().map(|(name, _)| *name).collect());
    let mut failures = Vec::new();
    for &(name, version) in VERSIONS {
        let (schema_digest, text_hash) = definition_fingerprints(name);
        let current = DefinitionPin {
            schema_digest,
            text_hash,
            version: [version.major, version.minor, version.patch],
        };
        if let Some(previous) = SHIPPED.definitions.get(name) {
            if previous == &current {
                continue;
            }
            let change = match (
                previous.schema_digest != current.schema_digest,
                previous.text_hash != current.text_hash,
            ) {
                (true, true) => Some("schema and text changed"),
                (true, false) => Some("schema changed"),
                (false, true) => Some("text changed"),
                (false, false) => None,
            };
            if current.version < previous.version {
                failures.push(format!(
                    "`{name}` in versions.rs is below its recorded version {:?}",
                    previous.version
                ));
                continue;
            }
            if let Some(change) = change.filter(|_| current.version == previous.version) {
                failures.push(format!(
                    "raise the version of `{name}` in versions.rs: its {change}"
                ));
                continue;
            }
        }
        failures.push(format!(
            "record `{name}` in shipped_pins.json under `definitions`: {}",
            serde_json::to_string(&current).unwrap()
        ));
    }
    for name in SHIPPED.definitions.keys() {
        if !names.contains(name.as_str()) {
            failures.push(format!("remove the stale definition pin for `{name}` from shipped_pins.json (leave historical schema pins intact)"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `output.read/v1` tells a runner which tools open a saved tool output. A
/// running session holds the pins from before the tag, so the tag must leave
/// every pin as it was.
#[test]
fn the_output_read_tag_is_on_its_tools_and_in_no_pin() {
    let tag = cortexkit_role_tool_provider::OUTPUT_READ_TOOL_TAG;
    let mut marked = std::collections::BTreeSet::new();
    for tool in current_pin_tools() {
        let has_tag = tool.capabilities.iter().any(|entry| entry == tag);
        assert_eq!(
            has_tag,
            matches!(tool.name.as_str(), "read" | "grep" | "bash"),
            "{}",
            tool.name
        );
        if has_tag {
            marked.insert(tool.name.as_str());
        }
        let mut before = tool.clone();
        before.capabilities.retain(|entry| entry != tag);
        assert_eq!(
            before.schema_pin().encode().unwrap(),
            tool.schema_pin().encode().unwrap()
        );
    }
    assert_eq!(marked.len(), 3);
    for preset in CatalogPreset::ALL {
        for served in served_tools(preset) {
            let mut before = served.catalog.clone();
            before.capabilities.retain(|entry| entry != tag);
            let arguments = match before.name.as_str() {
                "read" => json!({"path":"src/main.rs"}),
                "grep" => json!({"pattern":"main"}),
                "bash" => json!({"command":"true", "description":"Do nothing"}),
                _ => continue,
            };
            let mut call = ToolCallRequest::new(&before.name, arguments);
            call.preset = Some(preset.name().into());
            call.schema_pin = Some(before.schema_pin().encode().unwrap());
            admit(&call).unwrap();
        }
    }
}
