
use super::*;
#[test]
fn catalog_modes_match_exact_tool_table_and_keep_all_classic_tools() {
    use cortexkit_role_tool_provider::{
        catalog::{check_modes, serves_call_mode},
        CallMode,
    };
    let table = [
        ("bash", false),
        ("powershell", false),
        ("read", true),
        ("write", false),
        ("edit", false),
        ("patch", false),
        ("grep", true),
        ("glob", true),
        ("search", true),
        ("outline", true),
        ("zoom", true),
        ("inspect", false),
        ("callgraph", true),
        ("conflicts", false),
        ("ast_search", false),
        ("ast_replace", false),
        ("delete", false),
        ("move", false),
        ("import", false),
        ("safety", false),
        ("bash_status", false),
        ("bash_kill", false),
        ("bash_write", false),
    ];
    let head = tools(&[], true);
    assert_eq!(head.len(), table.len());
    for (name, flow) in table {
        let tool = head.iter().find(|tool| tool.name == name).unwrap();
        let expected = if flow {
            vec![CallMode::Classic, CallMode::Codemode, CallMode::Flow]
        } else {
            vec![CallMode::Classic, CallMode::Codemode]
        };
        assert_eq!(tool.modes.as_ref(), Some(&expected), "{name}");
        check_modes(tool).unwrap();
        assert!(serves_call_mode(tool, &CallMode::Classic), "{name}");
        assert!(
            !serves_call_mode(tool, &CallMode::Unknown("future".into())),
            "{name}"
        );
    }
    for preset in [CatalogPreset::Worker, CatalogPreset::Reader] {
        for tool in tools_for_session(preset, &[], true, false, false) {
            check_modes(&tool).unwrap();
            assert!(serves_call_mode(&tool, &CallMode::Classic));
            if tool.name == "bash_watch" {
                assert_eq!(tool.modes, Some(vec![CallMode::Classic]));
            } else {
                assert_eq!(
                    tool.modes,
                    head.iter()
                        .find(|head| head.name == tool.name)
                        .unwrap()
                        .modes
                );
            }
        }
    }
}

#[test]
fn ledger_scope_owner_and_route_principal_have_identical_canonical_bytes() {
    for principal in [
        subc_protocol::Principal::Direct,
        subc_protocol::Principal::Reserved {
            module_id: "agent".into(),
        },
        subc_protocol::Principal::Unverified,
    ] {
        let stamp = subc_protocol::scope::ScopeStamp::new(
            principal.clone(),
            "scope",
            7,
            subc_protocol::scope::ScopeKind::Head,
        )
        .with_owner_authorized(true);
        assert_eq!(
            ledger_scope(&stamp).owner.as_bytes(),
            super::super::principal_id(&Some(principal))
                .unwrap()
                .as_bytes()
        );
    }
}
use cortexkit_role_tool_provider::catalog::{check_flat_schema, structural_schema};
use std::collections::BTreeSet;

/// [`admit`] for a call on an unscoped route that names no preset.
fn admit_plain(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
) -> Result<CallerRole, ErrorBody> {
    admit(
        call,
        false,
        disabled,
        powershell_available,
        session,
        trusted,
    )
}

fn call(name: &str, arguments: Value) -> cortexkit_role_tool_provider::call::ToolCallRequest {
    serde_json::from_value(json!({"name": name, "arguments": arguments})).unwrap()
}

#[test]
fn tool_views_table_covers_all_current_schema_variants() {
    for preset in [CatalogPreset::Head, CatalogPreset::Worker] {
        for (base, remote, revision) in build_tools(preset) {
            for tool in std::iter::once(base).chain(remote).chain(revision) {
                if !matches!(tool.name.as_str(), "bash" | "edit" | "write" | "patch") {
                    continue;
                }
                let pin = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
                    .encode()
                    .unwrap();
                assert!(
                    super::super::tool_views::view(&pin).is_some(),
                    "missing current view {pin}"
                );
            }
        }
    }
}

#[test]
fn warm_admission_does_not_rebuild_catalog_or_validator() {
    let request = call("read", json!({"filePath": "src/main.rs", "limit": 200}));
    admit(&request, false, &[], true, "session", true).unwrap();
    let compiled = VALIDATORS_COMPILED.load(std::sync::atomic::Ordering::SeqCst);
    ADMISSION_WORK.with(|count| count.set((0, 0)));
    for _ in 0..12 {
        admit(&request, false, &[], true, "session", true).unwrap();
    }
    let work = ADMISSION_WORK.with(std::cell::Cell::get);
    assert_eq!(
        work,
        (0, 0),
        "catalog builds, validator compilations: {work:?}"
    );
    assert_eq!(
        VALIDATORS_COMPILED.load(std::sync::atomic::Ordering::SeqCst),
        compiled,
        "warm admission must not compile on another thread either"
    );
}

#[test]
fn admission_requires_session() {
    let error =
        admit_plain(&call("grep", json!({"pattern":"x"})), &[], true, "", true).unwrap_err();
    assert_eq!(error.code, errors::INVALID_REQUEST);
    assert_eq!(error.detail.unwrap()["field"], "session");
}

#[test]
fn admission_refuses_arguments_outside_served_schema() {
    let error = admit_plain(
        &call("grep", json!({"pattern":"x", "not_served": true})),
        &[],
        true,
        "session",
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, errors::INVALID_REQUEST);
    assert_eq!(error.detail.unwrap()["field"], "not_served");
}

#[test]
fn schema_argument_refusal_names_key_and_offers_served_spellings() {
    for (arguments, field, message) in [
            (
                json!({"stdoutOffset":0, "taskId":"bash-c1dd0f5b95c50e46"}),
                "stdoutOffset",
                "Argument \"stdoutOffset\" is not in the served schema; use \"outputOffset\".",
            ),
            (
                json!({"compressed":false, "outputOffset":0, "taskId":"bash-dcad1ef2841853fa"}),
                "compressed",
                "Argument \"compressed\" is not in the served schema. Served arguments: outputMode, outputOffset, stderrOffset, taskId.",
            ),
        ] {
            let error =
                admit_plain(&call("bash_status", arguments), &[], true, "session", true)
                    .unwrap_err();
            assert_eq!(error.code, errors::INVALID_REQUEST);
            assert_eq!(error.message, message);
            assert_eq!(error.detail, Some(json!({"field":field})));
        }
}

#[test]
fn schema_argument_refusal_bounds_and_quotes_malformed_keys() {
    let key = format!("bad\n{}", "🍏".repeat(1_000));
    let error = unserved_argument("read", &key, &serde_json::Map::new());
    assert_eq!(error.detail, Some(json!({"field":key})));
    assert_eq!(error.message.lines().count(), 1);
    assert_eq!(
        error.message,
        format!(
            "Argument \"bad\\n{}\"… is not in the served schema.",
            "🍏".repeat(76)
        )
    );
}

#[test]
fn admission_disables_companions_regardless_of_task_spelling() {
    for name in ["bash_status", "bash_kill", "bash_write"] {
        for arguments in [
            json!({"task_id":"x"}),
            json!({"taskId":"x"}),
            json!({"task_id":"x", "taskId":"x"}),
        ] {
            let error = admit_plain(
                &call(name, arguments),
                &[name.into()],
                true,
                "session",
                true,
            )
            .unwrap_err();
            assert_eq!(error.code, errors::TOOL_DISABLED, "{name}");
        }
    }
}

#[test]
fn admission_refuses_malformed_schema_pin() {
    let mut request = call("grep", json!({"pattern":"x"}));
    request.schema_pin = Some("malformed".into());
    let error = admit_plain(&request, &[], true, "session", true).unwrap_err();
    assert_eq!(error.code, errors::INVALID_REQUEST);
    assert_eq!(error.detail.unwrap()["field"], "schema_pin");
}

/// `role.describe` serves exactly the declaration pinned in the
/// conformance fixture: `role.describe`, `tool.catalog` and `tool.call`
/// plus `tool.withdraw`, `tool.yield`, `tool.stop_session`, `late_results` and `late_results.ack`,
/// and the root-confinement capability used for worker admission.
#[test]
fn slice_b_declaration_matches_independent_fixture_without_normalizing_other_fields() {
    let fixtures: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aft/tests/fixtures/tool_provider_conformance.json"
    )))
    .unwrap();
    let mut actual = describe();
    assert_eq!(actual["implementation_version"], env!("CARGO_PKG_VERSION"));
    actual["implementation_version"] = json!("<built-package-version>");
    assert_eq!(actual, fixtures["slice_b"]["declaration"]);
}

#[test]
fn every_served_capability_tag_is_defined_or_aft_namespaced() {
    // The commons checker accepts the role's defined unprefixed tags and
    // syntactically valid `<namespace>:<name>/v<N>` tags; AFT's own tags
    // must sit in the `aft` namespace.
    for (name, tag, _) in METADATA {
        if tag.is_empty() {
            continue;
        }
        cortexkit_role_tool_provider::check_capability_tag(tag)
            .unwrap_or_else(|problem| panic!("{name} carries {tag:?}: {problem}"));
        if tag.contains(':') {
            assert!(tag.starts_with("aft:"), "{name} carries foreign {tag:?}");
        } else {
            assert!(
                cortexkit_role_tool_provider::DEFINED_CAPABILITY_TAGS.contains(tag),
                "{name} carries undefined {tag:?}"
            );
        }
    }
}

#[test]
fn system_text_names_exactly_the_tools_served_beside_it() {
    let broca = json!({"system_text": {"preset": "broca", "params": {"worker": true}}});
    let reader = json!({
        "preset": "reader",
        "params": {"tools": ["glob", "grep", "read", "search"]},
        "system_text": {"preset": "reader"},
    });
    for (request, disabled, available) in [
        (broca.clone(), vec![], false),
        (broca.clone(), vec![], true),
        (broca, vec!["aft_outline".to_string()], true),
        (reader, vec![], true),
    ] {
        let reply = catalog(request.clone(), &disabled, available).unwrap();
        let mut served: Vec<String> = reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        served.sort();
        served.dedup();
        let named: Vec<String> =
            serde_json::from_value(reply["system_text"]["tool_names"].clone()).unwrap();
        assert_eq!(
            named, served,
            "{request} disabled={disabled:?} pwsh={available}"
        );
    }
    // A reply without system text carries no tool names.
    let reply = catalog(json!({}), &[], true).unwrap();
    assert!(reply.get("system_text").is_none());
}

fn system_text_facts() -> Value {
    json!({
        "model": {"provider": "other-provider", "id": "gpt-5"},
        "harness": {"id": "other-harness", "facts": ["files", "shell"]},
        "tools": ["other_tool", "read", "write"],
        "idle_start": ["another-sender", "sender"]
    })
}

#[test]
fn runner_guidance_token_counts() {
    for preset in CatalogPreset::ALL {
        let mut request = json!({
            "preset": preset.name(), "system_text": {"preset": preset.name()}
        });
        if preset == CatalogPreset::Head {
            request["params"] = json!({"model": {"provider": "vendor", "model": "gpt-5"}});
        }
        let reply = catalog(request, &[], true).unwrap();
        let text = reply["system_text"]["text"].as_str().unwrap();
        let tokens = aft_tokenizer::count_tokens(text).unwrap();
        assert!(tokens > 0);
        println!("runner guidance {}: {tokens} Claude tokens", preset.name());
    }
}

#[test]
fn system_text_facts_are_declared_and_preserved_for_rendering() {
    assert!(describe()["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("system-text-facts/v1")));
    let facts = system_text_facts();
    let (request, _) = validate_catalog_request(json!({
        "system_text": {"preset": "head"}, "facts": facts
    }))
    .unwrap();
    assert_eq!(serde_json::to_value(request.facts.unwrap()).unwrap(), facts);
}

#[test]
fn system_text_facts_leave_every_presets_text_and_catalog_bytes_unchanged() {
    let empty_facts = json!({
        "model": {"provider": "", "id": ""},
        "harness": {"id": "", "facts": []},
        "tools": [], "idle_start": []
    });
    for preset in CatalogPreset::ALL {
        for params in [
            json!({}),
            json!({"model": {"provider": "vendor", "model": "claude"}}),
            json!({"model": {"provider": "vendor", "model": "gpt-5"}}),
        ] {
            for (text_preset, text_params) in [
                (preset.name(), json!({})),
                ("broca", json!({"worker": false})),
                ("broca", json!({"worker": true})),
            ] {
                let mut body = json!({
                    "preset": preset.name(), "params": params,
                    "system_text": {"preset": text_preset, "params": text_params}
                });
                let without = catalog(body.clone(), &[], true).unwrap();
                let text = without["system_text"]["text"].as_str().unwrap();
                assert!(!text.is_empty());
                for facts in [system_text_facts(), empty_facts.clone()] {
                    body["facts"] = facts;
                    let with = catalog(body.clone(), &[], true).unwrap();
                    assert_eq!(
                        with["system_text"]["text"].as_str().unwrap().as_bytes(),
                        text.as_bytes()
                    );
                    assert_eq!(
                        serde_json::to_vec(&with).unwrap(),
                        serde_json::to_vec(&without).unwrap()
                    );
                }
            }
        }
    }
}

#[test]
fn malformed_system_text_facts_are_refused_by_name() {
    let valid = system_text_facts();
    for facts in [Value::Null, json!(false), json!([]), json!({})] {
        let error = catalog(
            json!({"system_text": {"preset": "head"}, "facts": facts}),
            &[],
            true,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(errors::invalid_request_field(&error), Some("facts"));
    }
    for pointer in [
        "/model",
        "/model/provider",
        "/model/id",
        "/harness",
        "/harness/id",
        "/harness/facts",
        "/tools",
        "/idle_start",
    ] {
        let mut facts = valid.clone();
        *facts.pointer_mut(pointer).unwrap() = Value::Null;
        let error = catalog(json!({"facts": facts}), &[], true).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(errors::invalid_request_field(&error), Some("facts"));
    }
    for pointer in ["/tools", "/idle_start", "/harness/facts"] {
        for names in [
            json!(["z", "a"]),
            json!(["a", "a"]),
            json!([""]),
            json!([null]),
        ] {
            let mut facts = valid.clone();
            *facts.pointer_mut(pointer).unwrap() = names;
            let error = catalog(json!({"facts": facts}), &[], true).unwrap_err();
            assert_eq!(error.code, "invalid_request");
            assert_eq!(errors::invalid_request_field(&error), Some("facts"));
        }
    }
    for pointer in ["", "/model", "/harness"] {
        let mut facts = valid.clone();
        facts
            .pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("unknown".into(), json!(true));
        let error = catalog(json!({"facts": facts}), &[], true).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(errors::invalid_request_field(&error), Some("facts"));
    }
}

#[test]
fn no_legacy_tool_name_shadows_a_role_operation() {
    // Legacy routes answer role.describe and tool.catalog and refuse the
    // other role ops before the plugin grammar runs, so a tool spelled
    // like a role op would become unreachable on legacy routes.
    let mut names: BTreeSet<String> = BTreeSet::new();
    for available in [false, true] {
        names.extend(tools(&[], available).into_iter().map(|tool| tool.name));
    }
    names.extend(METADATA.iter().map(|(name, _, _)| name.to_string()));
    names.extend(crate::feature_config::CANONICAL_TOOLS.map(String::from));
    for (alias, canonical) in crate::feature_config::LEGACY_TOOL_ALIASES {
        names.insert(alias.to_string());
        names.insert(canonical.to_string());
    }
    let prefixed: Vec<String> = names.iter().map(|name| format!("aft_{name}")).collect();
    names.extend(prefixed);
    for op in [
        cortexkit_role_tool_provider::ops::ROLE_DESCRIBE,
        cortexkit_role_tool_provider::ops::TOOL_CATALOG,
        cortexkit_role_tool_provider::ops::TOOL_WITHDRAW,
        cortexkit_role_tool_provider::ops::LATE_RESULTS,
        cortexkit_role_tool_provider::ops::LATE_RESULTS_ACK,
        "tool.call",
    ] {
        assert!(recognized_operation(op), "{op} is a role operation");
    }
    for name in &names {
        assert!(
            !recognized_operation(name),
            "legacy tool name {name:?} is also a role operation"
        );
    }
}

#[test]
fn bind_role_versions_are_explicit_and_unknown_versions_fail_closed() {
    assert_eq!(route_role(None).unwrap(), RouteRole::Legacy);
    assert_eq!(
        route_role(Some(&BTreeMap::from([("other-role".into(), "v2".into())]))).unwrap(),
        RouteRole::Legacy
    );
    for version in ["v1", "v2", "1", ""] {
        let versions = BTreeMap::from([("tool-provider".into(), version.into())]);
        let result = route_role(Some(&versions));
        if version == "v1" {
            assert_eq!(result.unwrap(), RouteRole::ToolProviderV1);
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, "unsupported_role_version");
            assert_eq!(error.detail.unwrap()["versions"], json!(["v1"]));
        }
    }
    assert!(
        serde_json::from_value::<BTreeMap<String, String>>(json!({"tool-provider": 1})).is_err()
    );
}

#[test]
fn metadata_is_a_bijection_with_host_manifest_and_disable_keys() {
    let expected: BTreeSet<_> = METADATA.iter().map(|(name, _, _)| *name).collect();
    assert_eq!(expected.len(), 23);
    for available in [false, true] {
        let inventory = tools(&[], available);
        assert_eq!(inventory.len(), if available { 23 } else { 22 });
        for tool in &inventory {
            assert!(expected.contains(tool.name.as_str()));
            assert_eq!(tool.semantics, if tool.name == "bash" { 3 } else { 1 });
            assert!(!tool.capabilities.is_empty());
            assert_eq!(
                tool.result_ops,
                matches!(tool.name.as_str(), "read" | "bash")
                    .then(|| vec!["prepend".into(), "append".into()])
            );
            assert!(tool.description.is_some());
            assert!(tool.input_schema.get("description").is_none());
            assert!(check_flat_schema(&tool.input_schema).is_ok());
            assert_eq!(
                schema_digest(&tool.input_schema).unwrap(),
                tool.schema_digest
            );
            let key = crate::tool_gate::canonical_tool_name(&tool.name).unwrap();
            let filtered = tools(&[key.into()], available);
            assert!(!filtered.iter().any(|entry| entry.name == tool.name));
            assert_eq!(filtered.len(), inventory.len() - 1);
        }
        if available {
            assert_eq!(
                inventory
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<BTreeSet<_>>(),
                expected
            );
        }
    }
}

/// Only a session with `revision_reads` on is offered `ref`, and only on
/// read, outline and zoom; admission accepts a `ref` call from any session
/// so the command can refuse it by name when the setting is off.
#[test]
fn only_revision_read_sessions_are_offered_ref() {
    for preset in CatalogPreset::ALL {
        for enabled in [false, true] {
            for tool in tools_for_session(preset, &[], true, false, enabled) {
                let offered = tool.input_schema["properties"].get("ref").is_some();
                let eligible = matches!(tool.name.as_str(), "read" | "outline" | "zoom");
                assert_eq!(offered, enabled && eligible, "{preset:?} {}", tool.name);
            }
        }
    }
    // Fill the read schema's required path argument under whatever name
    // the catalog uses for it, then add `ref`.
    let read = tools_for_session(CatalogPreset::Head, &[], true, false, true)
        .into_iter()
        .find(|tool| tool.name == "read")
        .unwrap();
    let mut arguments = serde_json::Map::new();
    for name in read.input_schema["required"].as_array().unwrap() {
        arguments.insert(name.as_str().unwrap().into(), json!("src/a.rs"));
    }
    arguments.insert("ref".into(), json!("main"));
    let request = call("read", Value::Object(arguments));
    assert!(admit(&request, false, &[], true, "session", true).is_ok());
}

#[test]
fn worker_shell_calls_with_old_semantics_pins_are_refused() {
    for name in ["bash", "bash_watch"] {
        let (old, current) = if name == "bash" { (1, 3) } else { (1, 2) };
        let tool = tools_for_session(CatalogPreset::Worker, &[], true, false, false)
            .into_iter()
            .find(|tool| tool.name == name)
            .unwrap();
        let arguments = if name == "bash" {
            json!({"command":"echo","description":"Print the requested test output"})
        } else {
            json!({"taskId":"bash-0123456789abcdef"})
        };
        let mut request = call(name, arguments);
        request.preset = Some("worker".into());
        request.schema_pin = Some(
            SchemaPin::new(
                name,
                if name == "bash" {
                    "da852fe71bf96fc7597ea7236d99a23f311dbd1d32f6ef026259c7140a70fc0a"
                } else {
                    &tool.schema_digest
                },
                old,
            )
            .encode()
            .unwrap(),
        );
        let refusal = admit(&request, false, &[], true, "session", true).unwrap_err();
        if name == "bash" {
            assert_eq!(refusal.code, "tool_major_changed");
        } else {
            assert_eq!(refusal.code, "tool_semantics_changed");
            assert_eq!(
                refusal.detail.unwrap(),
                json!({"tool":name,"expected":old,"current":current})
            );
        }
        request.schema_pin = Some(
            SchemaPin::new(name, &tool.schema_digest, current)
                .encode()
                .unwrap(),
        );
        assert_eq!(
            admit(&request, false, &[], true, "session", true).unwrap(),
            CallerRole::Worker
        );
        request.schema_pin = None;
        assert_eq!(
            admit(&request, false, &[], true, "session", true).unwrap(),
            CallerRole::Worker
        );
    }
}

const REGENERATE_CATALOG: &str =
        "cargo test -p aft-subc --test tool_provider --features test-hooks --locked -- subc::tool_provider::tests::regenerate_tool_provider_catalog --exact --ignored";
const REGENERATE_PLATFORM_CATALOG: &str =
        "cargo test -p aft-subc --test tool_provider --features test-hooks --locked -- subc::tool_provider::tests::regenerate_tool_provider_catalog_platform --exact --ignored";
const NOTICE_TEMPLATE_VECTORS: &str = "../../test-vectors/aft-notice-templates-v1.3";

fn notice_template_vectors() -> BTreeMap<String, String> {
    use crate::subc::runner_notices::notice_templates::{self as notices, Notice, Target};
    use sha2::{Digest, Sha256};
    let _legacy_catalog = versions::legacy_catalog();
    let mut files = BTreeMap::new();
    files.insert(
            "README.md".into(),
            concat!(
                "# AFT notice templates v1.3\n\n",
                "These opt-in `tool.catalog` replies and example `session.send` requests follow\n",
                "`aft-notice-templates-v1.2`. The head and worker catalogs advertise `patch`\n",
                "instead of `apply_patch` and no longer advertise `status`. Catalogs explain\n",
                "how `path` narrows `search` and `conflicts`, now at version 1.1.0, and mark\n",
                "the tools available through federation with `remote: true`.\n",
                "The `*.sends.json` files and earlier vector versions remain unchanged.\n\n",
                "Regenerate with `cargo test -p aft-subc --lib regenerate_notice_template_vectors -- --ignored`;\n",
                "`notice_template_vectors_match_samples` compares every byte.\n",
            ).into(),
        );
    for preset in ["head", "worker", "reader"] {
        let reply = catalog(
            json!({"preset": preset, "notice_templates": true}),
            &[],
            false,
        )
        .unwrap();
        let reply = catalog_with_linux_shell_mark(
            reply,
            CatalogPreset::parse("preset", Some(preset)).unwrap(),
        );
        files.insert(
            format!("{preset}.catalog.json"),
            format!("{}\n", serde_json::to_string_pretty(&reply).unwrap()),
        );
        let mut sends = vec![];
        for template in notices::templates(preset) {
            let slots = match template.id.as_str() {
                notices::CODE_SEARCH => notices::code_search_slots(
                    Some(if preset == "worker" {
                        "search"
                    } else {
                        "aft_search"
                    }),
                    "bash",
                ),
                notices::PREFER_TOOL => json!({"tool":"read", "shell":"bash"}),
                _ => {
                    json!({"count":3, "span":42, "instruction": crate::response_finalize::repeat_instruction(preset == "worker", preset == "worker", false)})
                }
            };
            let id = match template.id.as_str() {
                notices::CODE_SEARCH => notices::CODE_SEARCH,
                notices::PREFER_TOOL => notices::PREFER_TOOL,
                notices::IDENTICAL => notices::IDENTICAL,
                _ => notices::DRIFTING,
            };
            let notice = Notice::template(id, slots, String::new(), Target::Text);
            let request = super::super::runner_notices::nudge_request(
                "example-call",
                &notice,
                preset,
                1700000000000,
                true,
                false,
            );
            sends.push(json!({"method":"session.send", "params":request}));
        }
        files.insert(
            format!("{preset}.sends.json"),
            format!("{}\n", serde_json::to_string_pretty(&sends).unwrap()),
        );
    }
    let sums = files
        .iter()
        .map(|(path, text)| format!("{:x}  {path}\n", Sha256::digest(text.as_bytes())))
        .collect::<String>();
    files.insert("SHA256SUMS".into(), sums);
    files
}

#[test]
fn notice_template_vectors_match_samples() {
    let root =
        std::path::Path::new(crate::test_support::manifest_dir()).join(NOTICE_TEMPLATE_VECTORS);
    for (path, expected) in notice_template_vectors() {
        assert_eq!(
            std::fs::read_to_string(root.join(&path)).unwrap(),
            expected,
            "{path}"
        );
    }
}

#[test]
#[ignore = "explicit sample regeneration, not a verification gate"]
fn regenerate_notice_template_vectors() {
    let root =
        std::path::Path::new(crate::test_support::manifest_dir()).join(NOTICE_TEMPLATE_VECTORS);
    std::fs::create_dir_all(&root).unwrap();
    for (path, text) in notice_template_vectors() {
        let path = root.join(path);
        if std::fs::read_to_string(&path).as_deref().ok() != Some(text.as_str()) {
            std::fs::write(path, text).unwrap();
        }
    }
}

#[test]
fn notice_templates_are_opt_in_preset_scoped_and_runner_validated() {
    use cortexkit_role_llm_runner::delivery_order::{check_plan, Template};
    for preset in ["head", "worker", "reader"] {
        let unasked = catalog(json!({"preset":preset}), &[], false).unwrap();
        let disabled = catalog(
            json!({"preset":preset, "notice_templates":false}),
            &[],
            false,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_vec(&unasked).unwrap(),
            serde_json::to_vec(&disabled).unwrap()
        );
        assert!(unasked.get("notice_templates").is_none());
        let answer = catalog(
            json!({"preset":preset, "notice_templates":true}),
            &[],
            false,
        )
        .unwrap();
        let decoded: CatalogAnswer = serde_json::from_value(answer.clone()).unwrap();
        let templates = decoded.notice_templates.unwrap();
        assert_eq!(templates.len(), if preset == "reader" { 2 } else { 4 });
        assert_ne!(answer["catalog_digest"], unasked["catalog_digest"]);
        let plan = json!({"senders":[{"module":"aft", "templates":templates}]});
        check_plan(plan.as_object().unwrap(), &["delivery_order"]).unwrap();
        for template in templates {
            let template: Template = serde_json::from_value(template).unwrap();
            if preset == "reader" {
                let text = serde_json::to_string(&template).unwrap();
                for forbidden in ["bash_watch", "bash_status", "bash_kill"] {
                    assert!(!text.contains(forbidden));
                }
            }
        }
        let digest = catalog(
            json!({"preset":preset, "notice_templates":true, "digest_only":true}),
            &[],
            false,
        )
        .unwrap();
        assert_eq!(digest["catalog_digest"], answer["catalog_digest"]);
    }
}

/// The catalog goldens: the `head` file AFT pinned before presets existed,
/// and one file holding the fixtures whose request names a preset: each
/// non-head preset, and `head` with and without a model. Both are
/// rewritten by the one helper and checked by the one golden test.
const CATALOG_FIXTURES: &[(&str, &str)] = &[
    (
        "../aft/tests/fixtures/tool_provider_catalog.json",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../aft/tests/fixtures/tool_provider_catalog.json"
        )),
    ),
    (
        "../aft/tests/fixtures/tool_provider_catalog_presets.json",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../aft/tests/fixtures/tool_provider_catalog_presets.json"
        )),
    ),
];

#[test]
#[ignore = "explicit fixture regeneration, not a verification gate"]
fn regenerate_tool_provider_catalog() {
    let _legacy_catalog = versions::legacy_catalog();
    for (relative, _) in CATALOG_FIXTURES {
        let path = std::path::Path::new(crate::test_support::manifest_dir()).join(relative);
        let mut fixtures: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for fixture in fixtures.as_array_mut().unwrap() {
            fixture["reply"] = render_catalog_fixture(fixture);
        }
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&fixtures).unwrap()),
        )
        .unwrap();
    }
    std::fs::write(
        Path::new(crate::test_support::manifest_dir())
            .join("../aft/tests/fixtures/tool_provider_bash_false_catalog.json"),
        serde_json::to_vec(&bash_false_catalog(BASH_FALSE_CONFIG)).unwrap(),
    )
    .unwrap();
}

fn render_catalog_fixture(fixture: &Value) -> Value {
    let disabled: Vec<String> = serde_json::from_value(fixture["disabled_tools"].clone()).unwrap();
    catalog_for_session_with(
        fixture["request"].clone(),
        &disabled,
        fixture["powershell_available"].as_bool().unwrap(),
        remote_runs(fixture),
        crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
        head_settings(fixture),
    )
    .unwrap()
}

mod catalog_platform {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aft/tests/fixtures/tool_provider_catalog_platform.rs"
    ));
}

const BASH_FALSE_FIXTURE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../aft/tests/fixtures/tool_provider_bash_false_catalog.json"
));

#[test]
#[ignore = "explicit fixture regeneration, not a verification gate"]
fn regenerate_tool_provider_catalog_platform() {
    let host = std::env::consts::OS;
    let os = match host {
        "linux" => "windows",
        "macos" | "windows" => host,
        _ => panic!("no catalog goldens for {host}"),
    };
    let _legacy_catalog = versions::legacy_catalog();
    let mut overrides = serde_json::Map::new();
    let mut record = |name: &str, preset, linux: &Value, mut actual: Value| {
        if host == "linux" {
            assert_eq!(actual, *linux, "regenerate the Linux golden {name}");
            // Windows renders the same guidance as Linux. Reproduce its
            // catalog by omitting Bash's federation marker.
            catalog_platform::omit_bash_remote(&mut actual);
            let digest = catalog_content_digest(actual.clone(), preset);
            actual["generation"] = json!(digest);
            actual["catalog_digest"] = json!(digest);
        }
        let mut entry = json!({"digest": actual["catalog_digest"]});
        if linux.get("system_text") != actual.get("system_text") {
            entry["system_text"] = actual["system_text"].clone();
        }
        let expected = catalog_platform::apply_overrides(linux.clone(), &entry);
        assert!(
            serde_json::to_vec(&actual).unwrap() == serde_json::to_vec(&expected).unwrap(),
            "{os}/{name}: {}",
            catalog_golden_difference(&expected, &actual, "reply")
        );
        assert!(overrides.insert(name.into(), entry).is_none());
    };
    for (_, raw) in CATALOG_FIXTURES {
        let fixtures: Value = serde_json::from_str(raw).unwrap();
        for fixture in fixtures.as_array().unwrap() {
            record(
                fixture["name"].as_str().unwrap(),
                CatalogPreset::parse("preset", fixture["request"]["preset"].as_str()).unwrap(),
                &fixture["reply"],
                render_catalog_fixture(fixture),
            );
        }
    }
    record(
        "legacy_bash_false",
        CatalogPreset::Head,
        &serde_json::from_slice(BASH_FALSE_FIXTURE).unwrap(),
        bash_false_catalog(BASH_FALSE_CONFIG),
    );
    let path = std::env::var_os("AFT_CATALOG_PLATFORM_OUTPUT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(crate::test_support::manifest_dir()).join(format!(
                "../aft/tests/fixtures/tool_provider_catalog_{os}.json"
            ))
        });
    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(&overrides).unwrap()),
    )
    .unwrap();
}

#[test]
#[ignore = "explicit fixture regeneration, not a verification gate"]
fn regenerate_tool_provider_system_text() {
    let mut fixtures = serde_json::Map::new();
    for (disabled, worker, name) in [
        (vec![], false, "all_tools_worker_false"),
        (vec![], true, "all_tools_worker_true"),
        (vec!["bash".into()], false, "bash_disabled_worker_false"),
    ] {
        let reply = catalog(
            json!({"system_text": {"preset": "broca", "params": {"worker": worker}}}),
            &disabled,
            true,
        )
        .unwrap();
        fixtures.insert(name.into(), reply["system_text"]["text"].clone());
    }
    let path = Path::new(crate::test_support::manifest_dir())
        .join("../aft/tests/fixtures/tool_provider_system_text.json");
    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(&fixtures).unwrap()),
    )
    .unwrap();
}

#[test]
fn full_catalog_goldens_and_digest_only_have_exact_identity() {
    let _legacy_catalog = versions::legacy_catalog();
    let platform = catalog_platform::CatalogPlatform::native();
    let mut presets_seen = BTreeSet::new();
    for (_, raw) in CATALOG_FIXTURES {
        let fixtures: Value = serde_json::from_str(raw).unwrap();
        for fixture in fixtures.as_array().unwrap() {
            presets_seen.insert(
                fixture["request"]["preset"]
                    .as_str()
                    .unwrap_or("head")
                    .to_string(),
            );
            check_catalog_golden(fixture, &platform);
        }
    }
    let every: BTreeSet<String> = CatalogPreset::ALL
        .iter()
        .map(|preset| preset.name().to_string())
        .collect();
    assert_eq!(presets_seen, every, "every preset has a golden");
}

const BASH_FALSE_CONFIG: &str = r#"{"bash":false,"edit_mode":"hashline"}"#;

fn bash_false_catalog(doc: &str) -> Value {
    use crate::config_resolve::{resolve_config, ConfigTier};

    let result = resolve_config(&[ConfigTier {
        tier: "user".into(),
        source: "aft.jsonc".into(),
        doc: doc.into(),
    }]);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let config = result.config;
    assert!(!config.bash.enabled);
    catalog_for_session_with(
        json!({
            "preset": "head",
            "params": {"model": {"provider": "example", "model": "claude-opus-5-5"}},
            "system_text": {"preset": "head"}
        }),
        &config.disabled_tools,
        false,
        false,
        config.bash.worker_wait_max_ms,
        HeadSettings::from_config(&config),
    )
    .unwrap()
}

#[test]
fn legacy_bash_false_catalog_matches_pre_migration_bytes() {
    let _legacy_catalog = versions::legacy_catalog();
    // In hashline edit mode the description names shell reads that mint
    // line tags only when Bash rewriting is enabled. Pin that wording and
    // the background tool list in the same catalog.
    let platform = catalog_platform::CatalogPlatform::native();
    let linux = serde_json::from_slice(BASH_FALSE_FIXTURE).unwrap();
    let expected = platform.expected("legacy_bash_false", &linux);
    let expected_bytes = if cfg!(target_os = "linux") {
        BASH_FALSE_FIXTURE.to_vec()
    } else {
        serde_json::to_vec(&expected).unwrap()
    };
    let rewritten = crate::config_fix::migrate_user_config_text(BASH_FALSE_CONFIG).unwrap();
    assert!(rewritten.changed);
    for (source, doc) in [
        ("legacy", BASH_FALSE_CONFIG),
        ("rewritten", rewritten.text.as_str()),
    ] {
        let reply = bash_false_catalog(doc);
        let actual = serde_json::to_vec(&reply).unwrap();
        assert!(
            actual == expected_bytes,
            "{source}: catalog bytes differ: {}",
            catalog_golden_difference(&expected, &reply, "reply")
        );
    }
}

/// Whether a golden is for a session that may run commands remotely
/// (absent means it may not).
fn remote_runs(fixture: &Value) -> bool {
    fixture["remote_runs"].as_bool().unwrap_or(false)
}

/// The settings a golden's runner head follows: `head_settings` overrides
/// any of `background_bash`, `hashline` and `bash_rewrite`, and the rest
/// are those of a project with no AFT configuration.
fn head_settings(fixture: &Value) -> HeadSettings {
    let flag =
        |name: &str, default: bool| fixture["head_settings"][name].as_bool().unwrap_or(default);
    let defaults = HeadSettings::UNCONFIGURED;
    HeadSettings {
        background_bash: flag("background_bash", defaults.background_bash),
        hashline: flag("hashline", defaults.hashline),
        bash_rewrite: flag("bash_rewrite", defaults.bash_rewrite),
    }
}

// The published notice samples use the Linux catalog. Check the native
// omission before reconstructing those bytes on other platforms.
fn catalog_with_linux_shell_mark(mut reply: Value, preset: CatalogPreset) -> Value {
    if !cfg!(target_os = "linux") {
        if let Some(bash) = reply["tools"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|tool| tool["name"] == "bash")
        {
            assert!(bash.get("remote").is_none());
            let fields = bash.as_object_mut().unwrap();
            // CatalogTool serializes `remote` before the other members.
            *fields = std::iter::once(("remote".into(), json!(true)))
                .chain(std::mem::take(fields))
                .collect();
            let digest = catalog_content_digest(reply.clone(), preset);
            reply["generation"] = json!(digest);
            reply["catalog_digest"] = json!(digest);
        }
    }
    reply
}

fn check_catalog_golden(fixture: &Value, platform: &catalog_platform::CatalogPlatform) {
    let disabled: Vec<String> = serde_json::from_value(fixture["disabled_tools"].clone()).unwrap();
    let available = fixture["powershell_available"].as_bool().unwrap();
    let runon = remote_runs(fixture);
    let catalog = |request: Value, disabled: &[String], available: bool| {
        catalog_for_session_with(
            request,
            disabled,
            available,
            runon,
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            head_settings(fixture),
        )
    };
    let request = fixture["request"].clone();
    let actual = catalog(request.clone(), &disabled, available).unwrap();
    // The Commands paragraph names the macOS setuid limit only for
    // workers serving Bash on macOS.
    let generation = actual["generation"].clone();
    let catalog_digest = actual["catalog_digest"].clone();
    if let Some(text) = actual
        .get("system_text")
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
    {
        let serves_bash = actual["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .any(|name| name == "bash" || super::same_tool(name, "bash"));
        let is_worker = fixture["request"]["preset"].as_str() == Some("worker");
        assert_eq!(
            text.contains(super::guidance::MACOS_PS_NOTE),
            cfg!(target_os = "macos") && is_worker && serves_bash,
            "{}",
            fixture["name"]
        );
    }
    // `runon` is in bash's schema exactly when the session may run remotely.
    let bash_has_runon = actual["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["name"] == "bash")
        .any(|tool| tool["input_schema"]["properties"].get("runon").is_some());
    assert_eq!(
        bash_has_runon,
        runon
            && actual["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "bash"),
        "{}",
        fixture["name"]
    );
    let expected = platform.expected(fixture["name"].as_str().unwrap(), &fixture["reply"]);
    assert!(
        serde_json::to_vec(&actual).unwrap() == serde_json::to_vec(&expected).unwrap(),
        "full catalog bytes differ for {}: {}; regenerate with: {}",
        fixture["name"],
        catalog_golden_difference(&expected, &actual, "reply"),
        if cfg!(target_os = "linux") {
            REGENERATE_CATALOG
        } else {
            REGENERATE_PLATFORM_CATALOG
        }
    );
    assert_eq!(generation, catalog_digest);
    let mut digest_request = request;
    digest_request["digest_only"] = json!(true);
    assert_eq!(
        catalog(digest_request, &disabled, available).unwrap(),
        json!({"generation": generation, "catalog_digest": catalog_digest})
    );
    assert_eq!(
        catalog(fixture["request"].clone(), &disabled, available).unwrap(),
        actual
    );
}

fn catalog_golden_difference(expected: &Value, actual: &Value, path: &str) -> String {
    match (expected, actual) {
        (Value::Object(left), Value::Object(right)) => {
            for key in left.keys().chain(right.keys()) {
                if key == "generation" || key == "digest" || key.ends_with("_digest") {
                    continue;
                }
                if left.get(key) != right.get(key) {
                    if let (Some(left), Some(right)) = (left.get(key), right.get(key)) {
                        return catalog_golden_difference(left, right, &format!("{path}.{key}"));
                    }
                    return format!("{path}.{key}: member presence differs");
                }
            }
            format!("{path}: only digest members or serialized order differ")
        }
        (Value::Array(left), Value::Array(right)) => {
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                if left != right {
                    return catalog_golden_difference(left, right, &format!("{path}[{index}]"));
                }
            }
            format!(
                "{path}: expected {} items, actual {}",
                left.len(),
                right.len()
            )
        }
        _ => format!("{path}: expected {expected}, actual {actual}"),
    }
}

#[test]
fn broca_literals_and_preset_refusals() {
    let fixtures: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aft/tests/fixtures/tool_provider_system_text.json"
    )))
    .unwrap();
    for (disabled, worker, fixture) in [
        (vec![], false, "all_tools_worker_false"),
        (vec![], true, "all_tools_worker_true"),
        (vec!["bash".into()], false, "bash_disabled_worker_false"),
    ] {
        let answer = catalog(
            json!({"system_text": {"preset": "broca", "params": {"worker": worker}}}),
            &disabled,
            true,
        )
        .unwrap();
        assert_eq!(answer["system_text"]["text"], fixtures[fixture]);
        let text = answer["system_text"]["text"].as_str().unwrap();
        // A runner checks the text against `item_digest` from this reply
        // alone, as the SHA-256 hex of the exact text bytes.
        {
            use sha2::{Digest, Sha256};
            assert_eq!(
                answer["system_text"]["item_digest"].as_str().unwrap(),
                format!("{:x}", Sha256::digest(text.as_bytes()))
            );
        }
        // The preflight digest and the protocol crate's helper agree with
        // the independently computed item digest.
        assert_eq!(
            answer["system_text"]["preflight_digest"],
            answer["system_text"]["item_digest"]
        );
        assert_eq!(
            answer["system_text"]["item_digest"].as_str().unwrap(),
            system_text_digest(text)
        );
        assert!(!text.contains("bash_watch"));
        assert!(!text.contains("Long-running-commands"));
        assert_eq!(text.contains("wait: true"), disabled.is_empty());
    }
    for preset in ["opencode", "pi", "unknown", ""] {
        assert_eq!(
            errors::invalid_request_field(
                &catalog(json!({"system_text": {"preset": preset}}), &[], true).unwrap_err()
            ),
            Some("system_text.preset")
        );
    }
}

/// AFT offers no default system text, so a system-text item without a
/// preset is refused, byte for byte as it was while the contract's decoder
/// still required the preset.
#[test]
fn system_text_without_a_preset_is_refused_as_before() {
    for body in [
        json!({"system_text": {"params": {}}}),
        json!({"preset": "worker", "system_text": {"params": {"worker": true}}}),
        // The old decoder refused the missing preset before the unknown
        // catalog preset was ever looked at.
        json!({"preset": "bogus", "system_text": {"params": {}}}),
    ] {
        let error = catalog(body, &[], true).unwrap_err();
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            serde_json::to_value(errors::invalid_request(
                "arguments",
                "missing field `preset`"
            ))
            .unwrap()
        );
    }
}

fn names(reply: &Value) -> Vec<String> {
    reply["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect()
}

fn description<'a>(reply: &'a Value, tool: &str) -> &'a str {
    reply["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == tool)
        .and_then(|entry| entry["description"].as_str())
        .unwrap_or_else(|| panic!("{tool} is not served"))
}

/// Wording that promises a later wake-up or tells the session to end its
/// turn: right for a primary, false for a worker that nothing wakes.
const HEAD_ONLY_WORDING: &[&str] = &[
    "completion reminder",
    "end the turn",
    "end your turn",
    "remind you",
];

fn preset_request(preset: &str) -> Value {
    json!({"preset": preset, "system_text": {"preset": preset}})
}

#[test]
fn presetless_catalog_lists_exactly_the_served_presets() {
    let answer = catalog(json!({}), &[], false).unwrap();
    assert_eq!(answer["presets"], json!(["head", "worker", "reader"]));
    println!("PRESETLESS_CATALOG_JSON={answer}");
}

#[test]
fn route_default_preserves_discovery_and_validates_matching_system_text() {
    let (request, preset) = validate_catalog_request_with_default(
        json!({"system_text":{"preset":"worker"}}),
        CatalogPreset::Worker,
    )
    .unwrap();
    assert_eq!(preset, CatalogPreset::Worker);
    assert!(request.preset.is_none());
    for explicit in ["head", "reader"] {
        let (request, preset) =
            validate_catalog_request_with_default(preset_request(explicit), CatalogPreset::Worker)
                .unwrap();
        assert_eq!(preset.name(), explicit);
        assert_eq!(request.preset.as_deref(), Some(explicit));
    }
}

#[test]
fn preset_specific_catalog_omits_presets() {
    for preset in CatalogPreset::ALL {
        let answer = catalog(json!({"preset": preset.name()}), &[], false).unwrap();
        assert!(answer.get("presets").is_none(), "{}", preset.name());
    }
}

#[test]
fn head_preset_matches_presetless_content_except_discovery_and_fingerprint() {
    // Both requests serve head's tools and text. Only the preset-less
    // answer lists presets, so its content fingerprint is different.
    let without_discovery = |mut answer: Value| {
        for field in ["presets", "generation", "catalog_digest"] {
            answer.as_object_mut().unwrap().remove(field);
        }
        answer
    };
    for available in [false, true] {
        for (worker, text) in [(false, "broca"), (true, "broca"), (false, "head")] {
            let params = if text == "broca" {
                json!({"worker": worker})
            } else {
                json!({})
            };
            let unnamed = catalog(
                json!({"system_text": {"preset": "broca", "params": {"worker": worker}}}),
                &[],
                available,
            )
            .unwrap();
            let named = catalog(
                json!({"preset": "head", "system_text": {"preset": text, "params": params}}),
                &[],
                available,
            )
            .unwrap();
            assert_ne!(named["catalog_digest"], unnamed["catalog_digest"]);
            assert_eq!(
                without_discovery(named),
                without_discovery(unnamed),
                "pwsh={available} worker={worker} text={text}"
            );
        }
        let bare = catalog(json!({}), &[], available).unwrap();
        assert_eq!(
            without_discovery(catalog(json!({"preset": "head"}), &[], available).unwrap()),
            without_discovery(bare.clone())
        );
        assert!(!names(&bare).contains(&"bash_watch".to_string()));
    }
}

#[test]
fn worker_preset_adds_bash_watch_with_worker_wording() {
    for available in [false, true] {
        let head = catalog(preset_request("head"), &[], available).unwrap();
        let worker = catalog(preset_request("worker"), &[], available).unwrap();
        let mut expected = names(&head);
        let at = expected
            .iter()
            .position(|name| name == "bash_status")
            .unwrap()
            + 1;
        expected.insert(at, "bash_watch".into());
        assert_eq!(names(&worker), expected, "pwsh={available}");
        let watch = description(&worker, "bash_watch");
        assert!(watch.contains("never wakes you"), "{watch}");
        assert!(watch.contains("`bash.worker_wait_max_ms`, 30 minutes by default"));
        let mut worded = vec!["bash", "bash_status", "bash_watch"];
        if available {
            worded.push("powershell");
        }
        for tool in worded {
            let text = description(&worker, tool).to_lowercase();
            for phrase in HEAD_ONLY_WORDING {
                assert!(
                    !text.contains(phrase),
                    "worker {tool} says {phrase:?}: {text}"
                );
            }
            let entry = worker["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"] == tool)
                .unwrap();
            let nested = entry["input_schema"].to_string().to_lowercase();
            for phrase in HEAD_ONLY_WORDING {
                assert!(
                    !nested.contains(phrase),
                    "worker {tool} argument says {phrase:?}"
                );
            }
        }
        assert!(description(&worker, "bash").contains("bash_watch"));
        assert!(description(&head, "bash").contains("completion reminder"));
        // Shared tools keep their pins, so a call built against either
        // preset's catalog is admitted the same way.
        for tool in worker["tools"].as_array().unwrap() {
            if let Some(head_tool) = head["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"] == tool["name"])
            {
                assert_eq!(tool["schema_digest"], head_tool["schema_digest"]);
            }
        }
        let text = worker["system_text"]["text"].as_str().unwrap();
        {
            use sha2::{Digest, Sha256};
            assert_eq!(
                worker["system_text"]["item_digest"].as_str().unwrap(),
                format!("{:x}", Sha256::digest(text.as_bytes()))
            );
        }
        // The preflight digest and the protocol crate's helper agree with
        // the independently computed item digest.
        assert_eq!(
            worker["system_text"]["preflight_digest"],
            worker["system_text"]["item_digest"]
        );
        assert_eq!(
            worker["system_text"]["item_digest"].as_str().unwrap(),
            system_text_digest(text)
        );
        assert!(text.contains("bash_watch"), "{text}");
        assert!(text.contains("bash.worker_wait_max_ms, 30 minutes by default"));
        for phrase in HEAD_ONLY_WORDING {
            assert!(!text.to_lowercase().contains(phrase), "{phrase:?}: {text}");
        }
        let named: Vec<String> =
            serde_json::from_value(worker["system_text"]["tool_names"].clone()).unwrap();
        let mut served = names(&worker);
        served.sort();
        assert_eq!(named, served);
    }
    // `bash_watch` follows its own disable key and `bash`.
    for disabled in ["bash_watch", "bash"] {
        let reply = catalog(json!({"preset": "worker"}), &[disabled.into()], true).unwrap();
        assert!(
            !names(&reply).contains(&"bash_watch".to_string()),
            "{disabled}"
        );
    }
}

#[test]
fn bash_catalog_descriptions_follow_served_tool_names_and_watch() {
    let head = catalog(preset_request("head"), &[], false).unwrap();
    assert!(description(&head, "bash").contains("use search (a question, or a pattern ranked by relevance), grep (every matching line), read, outline or zoom."));
    assert!(!description(&head, "bash").contains("bash_watch"));

    let request = model_request("head", "gpt-5.5");
    let head = catalog(request.clone(), &[], false).unwrap();
    let text = description(&head, "bash");
    assert!(text.contains("use aft_search (a question, or a pattern ranked by relevance), grep (every matching line), read, aft_outline or aft_zoom."));
    assert!(text.contains("bash_watch is for a short remaining wait;"));

    let kept = ["bash", "aft_search", "aft_zoom"];
    let mut selected = request.clone();
    selected["params"]["tools"] = json!(kept);
    let narrowed = catalog(selected, &[], false).unwrap();
    let expected: Vec<_> = head["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| kept.contains(&tool["name"].as_str().unwrap()))
        .collect();
    assert_eq!(
        serde_json::to_vec(&narrowed["tools"]).unwrap(),
        serde_json::to_vec(&expected).unwrap(),
    );

    let disabled: Vec<_> = names(&head)
        .into_iter()
        .filter(|name| !kept.contains(&name.as_str()))
        .map(|name| {
            crate::tool_gate::canonical_tool_name(&name)
                .map(str::to_owned)
                .unwrap_or(name)
        })
        .collect();
    let restricted = catalog(request, &disabled, false).unwrap();
    assert_eq!(
        names(&restricted).into_iter().collect::<BTreeSet<_>>(),
        kept.map(str::to_owned).into_iter().collect(),
    );
    let text = description(&restricted, "bash");
    assert!(text.contains("use aft_search (a question, or a pattern ranked by relevance), aft_zoom. When a list is cut,"));
    assert!(text.contains("pty: true runs interactive programs."));
    assert!(!text.contains("bash_watch"));

    let worker = catalog(
        preset_request("worker"),
        &["bash_status".into(), "aft_search".into(), "aft_zoom".into()],
        false,
    )
    .unwrap();
    let text = description(&worker, "bash");
    assert!(text.contains("then wait on it with bash_watch before you report."));
    assert!(!text.contains("bash_status"));
    assert!(text.contains("use grep (every matching line), read, outline."));
}

#[test]
fn reader_preset_serves_only_read_tools() {
    for available in [false, true] {
        let reader = catalog(preset_request("reader"), &[], available).unwrap();
        let served: BTreeSet<String> = names(&reader).into_iter().collect();
        let expected: BTreeSet<String> = READER_TOOLS.iter().map(|name| name.to_string()).collect();
        assert_eq!(served, expected, "pwsh={available}");
        let text = reader["system_text"]["text"].as_str().unwrap();
        assert!(text.contains("read-only"), "{text}");
        assert!(!text.contains("Use bash"), "{text}");
    }
    let reply = catalog(json!({"preset": "reader"}), &["aft_outline".into()], true).unwrap();
    assert!(!names(&reply).contains(&"outline".to_string()));
}

/// Every `aft_<tool>` reference left in a served description, with whether
/// the reply serves a tool under exactly that spelling.
fn unresolved_references(reply: &Value) -> Vec<String> {
    let served = names(reply);
    let mut unresolved = Vec::new();
    for tool in reply["tools"].as_array().unwrap() {
        let text = tool["description"].as_str().unwrap_or_default();
        for reference in tool_references(text, &[]) {
            let spelled = &text[reference.start..reference.end];
            if !served.iter().any(|name| name == spelled) {
                unresolved.push(format!("{}: {spelled}", tool["name"]));
            }
        }
    }
    unresolved
}

#[test]
fn descriptions_name_only_tools_their_catalog_serves() {
    let disabled_sets: [&[&str]; 4] = [
        &[],
        &["aft_callgraph", "aft_inspect"],
        &["aft_zoom", "aft_search", "aft_safety"],
        &["aft_outline"],
    ];
    for preset in CatalogPreset::ALL {
        for disabled in disabled_sets {
            let disabled: Vec<String> = disabled.iter().map(|name| name.to_string()).collect();
            let reply = catalog(json!({"preset": preset.name()}), &disabled, true).unwrap();
            assert_eq!(
                unresolved_references(&reply),
                Vec::<String>::new(),
                "{} disabled={disabled:?}",
                preset.name()
            );
        }
    }
    // A reader catalog may serve outline, search and zoom without
    // callgraph; outline's description must not recommend callgraph then.
    let reply = catalog(
        json!({"preset": "reader"}),
        &["aft_callgraph".into(), "aft_inspect".into()],
        true,
    )
    .unwrap();
    let outline = description(&reply, "outline");
    assert!(!outline.contains("use callgraph"), "{outline}");
    assert!(
            outline.contains("prefer search + zoom on named symbols; use outline on a whole directory only for high-level structure mapping. zoom with `callgraph:true` gives one-level forward calls-out.\n"),
            "{outline}"
        );
    // Every tool served: only the spelling changes.
    let reply = catalog(json!({"preset": "reader"}), &[], true).unwrap();
    assert!(description(&reply, "outline").contains(
            "zoom with `callgraph:true` gives one-level forward calls-out; use callgraph only for reverse callers or multi-level traces."
        ));
}

/// Descriptions also name tools by their bare name, in two reference
/// forms: "the `edit` tool" / "the grep tool", and "use `read`". A
/// session that disabled `edit` but kept `write` must not be told to use
/// the `edit` tool; a call to it would be refused.
#[test]
fn bare_tool_references_follow_the_served_set() {
    const WRITE_ADVICE: &str =
        "Use it to create files or replace whole contents; for partial edits, use the `edit` tool.";
    let reply = catalog(json!({}), &["edit".into()], true).unwrap();
    assert!(!names(&reply).contains(&"edit".to_string()));
    let write = description(&reply, "write");
    assert!(!write.contains("`edit` tool"), "{write}");
    assert!(
        write.contains("Use it to create files or replace whole contents. Write very large"),
        "{write}"
    );
    let reply = catalog(json!({}), &["read".into()], true).unwrap();
    let grep = description(&reply, "grep");
    assert!(!grep.contains("`read`"), "{grep}");
    assert!(
        grep.contains("Returns matching lines with file paths and line numbers. Always"),
        "{grep}"
    );
    // Control: with `edit` served, the advice stays word for word.
    let reply = catalog(json!({}), &[], true).unwrap();
    assert!(description(&reply, "write").contains(WRITE_ADVICE));
    assert!(description(&reply, "grep").contains("use `read` for that"));
    // A backticked tool name that is not in a reference form is an
    // argument, not a tool: zoom's `callgraph` stays with callgraph off.
    let reply = catalog(json!({}), &["aft_callgraph".into()], true).unwrap();
    assert!(description(&reply, "zoom")
        .contains("Top-level `contextLines` and `callgraph` apply to every entry"));
}

#[test]
fn absent_tool_references_drop_the_smallest_readable_unit() {
    let served = ["zoom".to_string(), "outline".to_string()];
    let cases = [
        // A parenthetical goes with the space before it.
        (
            "Existing files are backed up (undo via aft_safety). Then more.",
            "Existing files are backed up. Then more.",
        ),
        // A `;` clause goes; a sentence that starts later is capitalized.
        (
            "prefer aft_search here; use aft_outline there.",
            "Use outline there.",
        ),
        (
            "aft_zoom gives calls-out; use aft_callgraph for callers.",
            "zoom gives calls-out.",
        ),
        // A sentence with no clause left goes, and so does a line left
        // empty, without leaving a run of blank lines.
        (
            "First.\n\nCall `aft_inspect` afterward.\n\nLast.",
            "First.\n\nLast.",
        ),
        (
            "- Keep\n- Backs up (via aft_safety undo)\n",
            "- Keep\n- Backs up\n",
        ),
        ("- Keep\n- Use aft_inspect\n", "- Keep\n"),
        // `aft_` before a name AFT does not define is plain text.
        ("See aft_unknown_tool.", "See aft_unknown_tool."),
        // The article follows the served name.
        (
            "Consider an aft_zoom pass, then an aft_outline.",
            "Consider a zoom pass, then an outline.",
        ),
        // Bare names count only in their reference forms.
        (
            "Rewrite it; for edits, use the `edit` tool. Pass `edit` or `callgraph` as text.",
            "Rewrite it. Pass `edit` or `callgraph` as text.",
        ),
        ("Lines only (use `read` for that).", "Lines only."),
        ("STOP — use the grep tool instead. Next.", "Next."),
        // An absent tool before a dash drops only the lead.
        (
            "To overwrite, use the `write` tool — `zoom` needs a mode. Next.",
            "`zoom` needs a mode. Next.",
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(resolve_tool_references(text, &served), expected, "{text}");
    }
}

/// The catalog advertises `path` for read, write and edit, but a session
/// that started on the older catalog still sends `filePath`, possibly with
/// that catalog's schema pin.
#[test]
fn old_catalog_file_path_calls_are_admitted_and_both_spellings_refused() {
    // The schema digests of the catalog that advertised `filePath`.
    const OLD_DIGESTS: [(&str, &str); 3] = [
        (
            "read",
            "ebd897cd5eb17d7ab3eaa037fafc9798cee370be1ea1309275d36cf99cca3b98",
        ),
        (
            "write",
            "183d52944d3d22b68816e38bd6bd165e8006b301b66765003240cc51f59bb1df",
        ),
        (
            "edit",
            "30cea47021d773a4abaa0409b9f1ec146a7dcac9673120fa8b372017b7575f71",
        ),
    ];
    let arguments = |name: &str, key: &str| match name {
        "read" => json!({key: "src/main.rs", "limit": 20}),
        "write" => json!({key: "src/main.rs", "content": "x"}),
        _ => json!({key: "src/main.rs", "edits": [{"oldString": "a", "newString": "b"}]}),
    };
    let reply = catalog(json!({}), &[], true).unwrap();
    for (name, old_digest) in OLD_DIGESTS {
        let entry = reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap();
        assert!(entry["input_schema"]["properties"].get("path").is_some());
        assert!(entry["input_schema"]["properties"]
            .get("filePath")
            .is_none());
        assert_ne!(entry["schema_digest"], old_digest, "{name}");
        assert!(
            legacy_file_path_digests(name).contains(&old_digest.to_string()),
            "{name}: {:?}",
            legacy_file_path_digests(name)
        );
        for key in ["path", "filePath"] {
            admit_plain(
                &call(name, arguments(name, key)),
                &[],
                true,
                "session",
                true,
            )
            .unwrap_or_else(|error| panic!("{name} {key}: {error:?}"));
        }
        let mut pinned = call(name, arguments(name, "filePath"));
        pinned.schema_pin = Some(SchemaPin::new(name, old_digest, 1).encode().unwrap());
        admit_plain(&pinned, &[], true, "session", true)
            .unwrap_or_else(|error| panic!("{name} old pin: {error:?}"));
        let mut both = arguments(name, "path");
        both["filePath"] = json!("src/main.rs");
        let error = admit_plain(&call(name, both), &[], true, "session", true).unwrap_err();
        assert_eq!(error.code, errors::INVALID_REQUEST, "{name}");
        assert_eq!(
            error.detail.unwrap(),
            json!({"field": "filePath", "conflicts_with": "path"})
        );
    }
    // Other tools take no `filePath`.
    let error = admit_plain(
        &call("grep", json!({"pattern": "x", "filePath": "src"})),
        &[],
        true,
        "session",
        true,
    )
    .unwrap_err();
    assert_eq!(error.detail.unwrap()["field"], "filePath");
}

#[test]
fn catalog_fingerprints_differ_across_presets_and_digest_only_agrees() {
    let mut seen = BTreeSet::new();
    for preset in CatalogPreset::ALL {
        for request in [
            json!({"preset": preset.name()}),
            preset_request(preset.name()),
        ] {
            let full = catalog(request.clone(), &[], true).unwrap();
            assert_eq!(full["generation"], full["catalog_digest"]);
            let mut digest_request = request.clone();
            digest_request["digest_only"] = json!(true);
            assert_eq!(
                catalog(digest_request, &[], true).unwrap(),
                json!({"generation": full["generation"], "catalog_digest": full["catalog_digest"]}),
                "{request}"
            );
            assert!(
                seen.insert(full["catalog_digest"].as_str().unwrap().to_string()),
                "{request} shares a fingerprint"
            );
        }
    }
}

/// The rule OpenCode's host uses to give a model `patch` instead of
/// `edit` and `write`, checked on real model ids and without regard to case.
#[test]
fn patch_goes_to_gpt_models_except_oss_and_gpt_4() {
    for (model, uses_patch) in [
        ("gpt-6.1-sol", true),
        ("gpt-6", true),
        ("gpt-5.5", true),
        ("GPT-5.5", true),
        ("gpt-4o", false),
        ("GPT-4o", false),
        ("gpt-oss-120b", false),
        ("claude-opus-5-5", false),
        ("gemini-3-pro", false),
        ("kimi-k3", false),
    ] {
        assert_eq!(model_uses_patch(model), uses_patch, "{model}");
    }
}

/// A catalog request in the shape Prefrontal core sends for a runner head.
fn model_request(preset: &str, model: &str) -> Value {
    json!({
        "preset": preset,
        "params": {"model": {"provider": "example", "model": model}},
        "system_text": {"preset": preset},
    })
}

/// The name a runner head's catalog serves a catalog tool under.
fn plugin_name(bare: &str) -> String {
    runner_tool_name(bare).to_string()
}

/// A runner head gets one edit family chosen by its model, no `status`,
/// `bash_watch` beside `bash_status` while background bash is on, and every
/// tool under the plugins' name. Its descriptions and system text name
/// tools only by the names it is served them under, and never an edit tool
/// it was not offered.
#[test]
fn a_runner_head_gets_its_models_edit_tools_and_the_plugin_names() {
    const EDIT_FAMILY: [&str; 3] = ["edit", "write", "patch"];
    for available in [false, true] {
        let without = catalog(preset_request("head"), &[], available).unwrap();
        for (model, served_edit_tools) in [
            ("gpt-5.5", &["patch"][..]),
            ("gpt-6.1-sol", &["patch"][..]),
            ("claude-opus-5-5", &["write", "edit"][..]),
            ("gpt-oss-120b", &["write", "edit"][..]),
            ("kimi-k3", &["write", "edit"][..]),
        ] {
            let reply = catalog(model_request("head", model), &[], available).unwrap();
            let mut expected: Vec<String> = names(&without)
                .into_iter()
                .filter(|name| {
                    !EDIT_FAMILY.contains(&name.as_str())
                        || served_edit_tools.contains(&name.as_str())
                })
                .map(|name| plugin_name(&name))
                .collect();
            let at = expected
                .iter()
                .position(|name| name == "bash_status")
                .unwrap()
                + 1;
            expected.insert(at, "bash_watch".into());
            assert_eq!(names(&reply), expected, "{model} pwsh={available}");
            for name in [
                "aft_callgraph",
                "aft_conflicts",
                "aft_import",
                "aft_inspect",
                "aft_outline",
                "aft_safety",
                "aft_search",
                "aft_zoom",
                "ast_grep_search",
                "ast_grep_replace",
                "aft_delete",
                "aft_move",
            ] {
                assert!(expected.iter().any(|served| served == name), "{name}");
            }
            let absent: Vec<&str> = EDIT_FAMILY
                .into_iter()
                .filter(|name| !served_edit_tools.contains(name))
                .collect();
            // Every catalog tool the head is served under another name.
            let renamed: Vec<&str> = METADATA
                .iter()
                .map(|(bare, _, _)| *bare)
                .filter(|bare| plugin_name(bare) != *bare)
                .collect();
            for tool in reply["tools"].as_array().unwrap() {
                let text = tool["description"].as_str().unwrap_or_default();
                for name in &absent {
                    for spelled in [
                        format!("`{name}` tool"),
                        format!("aft_{name}"),
                        format!("use `{name}`"),
                    ] {
                        assert!(
                            !text.contains(&spelled),
                            "{model}: {} names {spelled}",
                            tool["name"]
                        );
                    }
                }
                for bare in &renamed {
                    for (before, after) in BARE_TOOL_REFERENCE_FORMS {
                        let spelled = format!("{before}{bare}{after}");
                        assert!(
                            !text.contains(&spelled),
                            "{model}: {} names {spelled}",
                            tool["name"]
                        );
                    }
                }
            }
            assert_eq!(unresolved_references(&reply), Vec::<String>::new());
            let text = reply["system_text"]["text"].as_str().unwrap();
            for line in [
                    "`aft_search` is the primary code-search tool:",
                    "Then `aft_outline` for structure → `aft_zoom` for symbol(s).",
                    "STOP — use aft_search (concepts, identifiers, regex, literals), read, aft_outline, or aft_zoom instead.",
                    "**Relationships**: aft_callgraph for callers",
                    "**After edits**: run aft_inspect for diagnostics;",
                    "Pass wait: true when you need a long command's result before anything else.",
                ] {
                    assert!(text.contains(line), "{model}: {text}");
                }
            // Runner heads also get the watch sentence, which a model-less
            // head cannot use because its catalog has no bash_watch.
            let mut bare_text = text.to_string();
            for bare in &renamed {
                bare_text = bare_text.replace(&plugin_name(bare), bare);
            }
            bare_text = bare_text.replace(" Block on it with bash_watch only when nothing else is left, and never loop bash_status.", "");
            assert_eq!(bare_text, without["system_text"]["text"].as_str().unwrap());
            let mut sorted = expected.clone();
            sorted.sort();
            assert_eq!(reply["system_text"]["tool_names"], json!(sorted));
        }
    }
}

#[test]
fn catalog_tools_match_the_preset_and_model_matrix() {
    let reader = [
        "read",
        "grep",
        "glob",
        "search",
        "outline",
        "zoom",
        "callgraph",
        "inspect",
    ];
    let bare_extras = [
        "conflicts",
        "ast_search",
        "ast_replace",
        "delete",
        "move",
        "import",
        "safety",
    ];
    let head_names = [
        "read",
        "grep",
        "glob",
        "aft_search",
        "aft_outline",
        "aft_zoom",
        "aft_callgraph",
        "aft_inspect",
        "aft_conflicts",
        "ast_grep_search",
        "ast_grep_replace",
        "aft_delete",
        "aft_move",
        "aft_import",
        "aft_safety",
    ];
    for preset in ["head", "worker", "reader"] {
        for (model, edits) in [
            (Some("gpt-5.5"), &["patch"][..]),
            (Some("claude-opus-5-5"), &["edit", "write"][..]),
            (None, &["edit", "write", "patch"][..]),
        ] {
            let request = model.map_or_else(
                || preset_request(preset),
                |model| model_request(preset, model),
            );
            let mut expected = if preset == "head" && model.is_some() {
                head_names.to_vec()
            } else {
                reader.to_vec()
            };
            if preset != "reader" {
                expected.extend([
                    "bash",
                    "powershell",
                    "bash_status",
                    "bash_kill",
                    "bash_write",
                ]);
                if preset == "worker" || model.is_some() {
                    expected.push("bash_watch");
                }
                if preset == "worker" || model.is_none() {
                    expected.extend(bare_extras);
                }
                expected.extend(edits.iter().copied());
            }
            expected.sort_unstable();
            let reply = catalog(request, &[], true).unwrap();
            let mut actual = names(&reply);
            actual.sort_unstable();
            assert_eq!(actual, expected, "{preset} {model:?}");
            assert!(
                !reply.to_string().contains("apply_patch"),
                "{preset} {model:?}"
            );
        }
    }
    assert!(!names(&catalog(json!({}), &[], true).unwrap())
        .iter()
        .any(|name| name == "status"));
}

#[test]
fn catalog_legacy_disable_key_hides_patch() {
    for preset in ["head", "worker"] {
        let request = model_request(preset, "gpt-5.5");
        assert!(names(&catalog(request.clone(), &[], true).unwrap())
            .iter()
            .any(|name| name == "patch"));
        let filtered = catalog(request, &["apply_patch".into()], true).unwrap();
        assert!(!names(&filtered).iter().any(|name| name == "patch"));
    }
}

/// The catalog digest follows the tool set: models served different tools
/// get different digests, and models served the same tools share one, so a
/// consumer never reuses one model's catalog for a model that needs
/// another.
#[test]
fn catalog_digests_differ_by_tool_set_and_agree_within_one() {
    let full = |request: Value| catalog(request, &[], true).unwrap();
    let digest = |request: &Value| {
        let mut request = request.clone();
        request["digest_only"] = json!(true);
        catalog(request, &[], true).unwrap()["catalog_digest"].clone()
    };
    let gpt = model_request("head", "gpt-5.5");
    let other_gpt = model_request("head", "gpt-6.1-sol");
    let claude = model_request("head", "claude-opus-5-5");
    let gemini = model_request("head", "gemini-3-pro");
    let none = preset_request("head");
    // Same set: the whole answer, digest included, is the same.
    assert_eq!(full(gpt.clone()), full(other_gpt.clone()));
    assert_eq!(full(claude.clone()), full(gemini.clone()));
    let digests =
        [&gpt, &claude, &none].map(|request| full(request.clone())["catalog_digest"].clone());
    assert_ne!(digests[0], digests[1]);
    assert_ne!(digests[0], digests[2]);
    assert_ne!(digests[1], digests[2]);
    for request in [&gpt, &other_gpt, &claude, &gemini, &none] {
        assert_eq!(
            digest(request),
            full(request.clone())["catalog_digest"],
            "{request}"
        );
    }
}

/// `params.model` is exactly `{provider, model}` with non-empty strings;
/// anything else is refused naming `params.model`, on every preset. Any
/// other param beside a valid model is still refused by its own name.
#[test]
fn malformed_models_and_other_params_are_refused_by_name() {
    for preset in CatalogPreset::ALL {
        for model in [
            json!("gpt-5.5"),
            json!({"model": "gpt-5.5"}),
            json!({"provider": "openai", "model": ""}),
            json!({"provider": "openai", "model": "gpt-5.5", "variant": "high"}),
            json!(null),
        ] {
            let error = catalog(
                json!({"preset": preset.name(), "params": {"model": model}}),
                &[],
                true,
            )
            .unwrap_err();
            assert_eq!(
                errors::invalid_request_field(&error),
                Some("params.model"),
                "{} {model}",
                preset.name()
            );
        }
        let error = catalog(
            json!({"preset": preset.name(), "params": {
                "model": {"provider": "openai", "model": "gpt-5.5"},
                "capabilities": [],
            }}),
            &[],
            true,
        )
        .unwrap_err();
        assert_eq!(
            errors::invalid_request_field(&error),
            Some("params.capabilities")
        );
        assert_eq!(error.message, "unsupported catalog parameter");
    }
}

#[test]
fn catalog_tools_selects_final_model_names_and_keeps_their_entries() {
    let mut request = model_request("head", "gpt-5.5");
    let full = catalog(request.clone(), &[], true).unwrap();
    assert!(names(&full).contains(&"aft_search".to_owned()));
    request["params"]["tools"] = json!(["aft_search", "read"]);
    let selected = catalog(request.clone(), &[], true).unwrap();
    let expected: Vec<_> = full["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| matches!(tool["name"].as_str(), Some("read" | "aft_search")))
        .collect();
    assert_eq!(selected["tools"], json!(expected));
    assert_eq!(
        selected["system_text"]["tool_names"],
        json!(["aft_search", "read"])
    );
    let guidance = selected["system_text"]["text"].as_str().unwrap();
    assert!(guidance.contains("aft_search"));
    assert!(!guidance.contains("aft_outline"));
    assert!(!guidance.contains("**Commands**"));
    assert_ne!(selected["catalog_digest"], full["catalog_digest"]);
    request["digest_only"] = json!(true);
    assert_eq!(
        catalog(request.clone(), &[], true).unwrap(),
        json!({
            "generation": selected["generation"],
            "catalog_digest": selected["catalog_digest"],
        })
    );

    request["params"]["tools"] = json!(["search", false]);
    let error = catalog(request, &[], true).unwrap_err();
    assert_eq!(error.code, errors::INVALID_REQUEST);
    assert_eq!(
        errors::invalid_request_field(&error),
        Some("params.tools[0]")
    );
}

#[test]
fn catalog_remote_marks_shell_and_edit_only_where_their_calls_can_run() {
    let (_, preset) = validate_catalog_request(json!({"preset":"head"})).unwrap();
    let render = |hashline| {
        let (request, _) =
            validate_catalog_request(model_request("head", "claude-opus-5-5")).unwrap();
        catalog_for_route(
            request,
            preset,
            &[],
            true,
            (true, true),
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            false,
            HeadSettings {
                hashline,
                ..HeadSettings::UNCONFIGURED
            },
        )
        .unwrap()
        .answer
    };
    let ordinary = render(false);
    assert_eq!(tool(&ordinary, "edit")["remote"], true);
    assert_eq!(tool(&ordinary, "write")["remote"], true);
    assert!(tool(&ordinary, "read")["input_schema"]["properties"]
        .get("ref")
        .is_some());
    assert_eq!(tool(&ordinary, "read")["remote"], true);
    let bash = tool(&ordinary, "bash");
    assert!(bash["input_schema"]["properties"].get("runon").is_some());
    if cfg!(target_os = "linux") {
        assert_eq!(bash["remote"], true);
    } else {
        assert!(bash.get("remote").is_none());
    }
    let hashline = render(true);
    let edit = tool(&hashline, "edit");
    assert!(edit["input_schema"]["properties"].get("patch").is_some());
    assert!(edit.get("remote").is_none());
}

fn catalog_with(body: Value, head: HeadSettings) -> Value {
    catalog_for_session_with(
        body,
        &[],
        true,
        false,
        crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
        head,
    )
    .unwrap()
}

fn tool<'a>(reply: &'a Value, name: &str) -> &'a Value {
    reply["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not served"))
}

/// A runner head is served `bash_watch` exactly while background bash is
/// on and `bash` is served, with the plugin's head wording and arguments
/// less the async watches the module never delivers.
#[test]
fn a_runner_head_gets_bash_watch_while_background_bash_is_on() {
    let on = HeadSettings::UNCONFIGURED;
    let off = HeadSettings {
        background_bash: false,
        ..on
    };
    let request = model_request("head", "claude-opus-5-5");
    let reply = catalog_with(request.clone(), on);
    let watch = tool(&reply, "bash_watch");
    let properties = watch["input_schema"]["properties"].as_object().unwrap();
    assert_eq!(
        properties.keys().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            &"pattern".to_string(),
            &"taskId".to_string(),
            &"timeoutMs".to_string()
        ])
    );
    let description = watch["description"].as_str().unwrap();
    assert!(
            description.starts_with(
                "Watch a background bash task; a remote job ID works too. Sync waits default to 30s in a main session"
            ),
            "{description}"
        );
    assert!(
        description.contains("let the completion reminder wake you"),
        "{description}"
    );
    for async_only in [
        "async notification",
        "Async (background:true",
        "background:true +",
    ] {
        assert!(!description.contains(async_only), "{description}");
    }
    assert!(!properties["pattern"]["description"]
        .as_str()
        .unwrap()
        .contains("background:true"));
    assert_eq!(watch["semantics"], 1);
    let worker_watch = tool(&catalog_with(preset_request("worker"), on), "bash_watch").clone();
    assert_eq!(watch.get("modes"), worker_watch.get("modes"));
    assert!(watch["reply"].is_object(), "{watch}");
    let names = names(&reply);
    let at = names.iter().position(|name| name == "bash_status").unwrap();
    assert_eq!(names[at + 1], "bash_watch");
    assert!(!names_of(&catalog_with(request.clone(), off)).contains("bash_watch"));
    for disabled in ["bash", "bash_watch"] {
        let reply = catalog_for_session_with(
            request.clone(),
            &[disabled.into()],
            true,
            false,
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            on,
        )
        .unwrap();
        assert!(!names_of(&reply).contains("bash_watch"), "{disabled}");
    }
    // A head whose request names no model is not served it, whatever the settings.
    assert!(!names_of(&catalog_with(preset_request("head"), on)).contains("bash_watch"));
}

fn names_of(reply: &Value) -> BTreeSet<String> {
    names(reply).into_iter().collect()
}

/// A pin from a runner head's `bash_watch` is admitted for a head's call,
/// and the worker's own pin still is; a worker is never admitted the head's.
#[test]
fn runner_head_bash_watch_pins_are_admitted_for_head_calls() {
    let head = &RUNNER_HEAD_TOOLS.bash_watch.catalog;
    let pinned = |preset: &str, digest: &str, semantics: u64| {
        let mut request = call("bash_watch", json!({"taskId": "task", "timeoutMs": 5}));
        request.preset = Some(preset.into());
        request.schema_pin = Some(
            SchemaPin::new("bash_watch", digest, semantics)
                .encode()
                .unwrap(),
        );
        admit(&request, true, &[], true, "session", true)
    };
    assert!(pinned("head", &head.schema_digest, head.semantics).is_ok());
    let worker = served_tools(CatalogPreset::Worker)
        .iter()
        .find(|tool| tool.catalog.name == "bash_watch")
        .unwrap();
    assert!(pinned(
        "worker",
        &worker.catalog.schema_digest,
        worker.catalog.semantics
    )
    .is_ok());
    assert!(pinned(
        "head",
        &worker.catalog.schema_digest,
        worker.catalog.semantics
    )
    .is_ok());
    assert_eq!(
        pinned("worker", &head.schema_digest, head.semantics)
            .unwrap_err()
            .code,
        errors::TOOL_SCHEMA_CHANGED
    );
    assert_eq!(
        pinned("head", &head.schema_digest, 2).unwrap_err().code,
        errors::TOOL_SEMANTICS_CHANGED
    );
}

/// The hashline tag rule is worded as the plugin's `hashlineTagSourceSentence`
/// words it: the full rule ends AFT's hashline edit description, and the
/// bash rewrites and each navigation tool are named only when present.
#[test]
fn hashline_tag_rule_names_only_what_the_session_has() {
    let all = |_: &str| true;
    assert_eq!(
        hashline_edit_description(&hashline_tag_source_sentence(true, all)),
        crate::hashline::integration::HASHLINE_EDIT_DESCRIPTION
    );
    assert_eq!(
            hashline_tag_source_sentence(false, |name| name == "aft_search"),
            "Only `read` mint hashline tags. `grep`, `aft_search`, and conflict snippets do not. After navigation, call `read` on every file and range the patch addresses."
        );
    assert_eq!(
            hashline_tag_source_sentence(true, |_| false),
            "Only `read` (and accepted AFT `cat`/`head`/`tail` rewrites) mint hashline tags. `grep` and conflict snippets do not. After navigation, call `read` on every file and range the patch addresses."
        );
}

/// In hashline edit mode a runner head whose model gets `edit` is served
/// the hashline arm, and its system text carries the plugin's tag rule; a
/// GPT head (no `edit`), a head without a tagged `read` and a head without
/// a model keep the standard surface and register nothing that enables it.
#[test]
fn a_hashline_runner_head_gets_the_hashline_edit_and_tag_rule() {
    let hashline = HeadSettings {
        hashline: true,
        ..HeadSettings::UNCONFIGURED
    };
    let body = model_request("head", "claude-opus-5-5");
    let (request, preset) = validate_catalog_request(body.clone()).unwrap();
    let RenderedCatalog {
        answer: reply,
        registration,
        ..
    } = catalog_for_route(
        request,
        preset,
        &[],
        true,
        (false, false),
        crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
        false,
        hashline,
    )
    .unwrap();
    assert!(registration.unwrap().effective());
    let edit = tool(&reply, "edit");
    assert_eq!(edit["input_schema"]["required"], json!(["patch"]));
    assert_eq!(
        edit["schema_digest"],
        json!(RUNNER_HEAD_TOOLS.hashline_edit.catalog.schema_digest)
    );
    assert_eq!(
        edit["description"],
        json!(crate::hashline::integration::HASHLINE_EDIT_DESCRIPTION)
    );
    let text = reply["system_text"]["text"].as_str().unwrap();
    assert!(
        text.ends_with(&format!(
            "**Hashline edit tags**: {}\n",
            hashline_tag_source_sentence(true, |_| true)
        )),
        "{text}"
    );
    // The rule names only the navigation tools and bash rewrites present.
    let reply = catalog_for_session_with(
        body.clone(),
        &["aft_zoom".into()],
        true,
        false,
        crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
        HeadSettings {
            bash_rewrite: false,
            ..hashline
        },
    )
    .unwrap();
    let rule = hashline_tag_source_sentence(false, |name| name != "aft_zoom");
    assert!(tool(&reply, "edit")["description"]
        .as_str()
        .unwrap()
        .ends_with(&rule));
    assert!(reply["system_text"]["text"]
        .as_str()
        .unwrap()
        .contains(&rule));
    for (body, disabled) in [
        (model_request("head", "gpt-5.5"), vec![]),
        (body.clone(), vec!["read".to_string()]),
        (preset_request("head"), vec![]),
    ] {
        let (request, preset) = validate_catalog_request(body.clone()).unwrap();
        let RenderedCatalog {
            answer: reply,
            registration,
            ..
        } = catalog_for_route(
            request,
            preset,
            &disabled,
            true,
            (false, false),
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            false,
            hashline,
        )
        .unwrap();
        assert!(
            !registration.is_some_and(|registration| registration.effective()),
            "{body}"
        );
        let text = serde_json::to_string(&reply).unwrap();
        assert!(!text.contains("hashline"), "{body}");
    }
}

#[test]
fn unknown_presets_are_refused_by_name() {
    for preset in [
        "main",
        "Worker",
        "",
        "broca",
        "cortexkit-conformance-undefined-preset",
    ] {
        let error = catalog(json!({"preset": preset}), &[], true).unwrap_err();
        assert_eq!(
            errors::invalid_request_field(&error),
            Some("preset"),
            "{preset}"
        );
        assert!(
            error.message.contains(&format!("{preset:?}")),
            "{}",
            error.message
        );
    }
    // The text item names the catalog's preset or the legacy `broca`.
    for (catalog_preset, text) in [("worker", "reader"), ("reader", "head"), ("head", "worker")] {
        let error = catalog(
            json!({"preset": catalog_preset, "system_text": {"preset": text}}),
            &[],
            true,
        )
        .unwrap_err();
        assert_eq!(
            errors::invalid_request_field(&error),
            Some("system_text.preset"),
            "{catalog_preset}/{text}"
        );
    }
    let error = catalog(
            json!({"preset": "worker", "system_text": {"preset": "worker", "params": {"worker": true}}}),
            &[],
            true,
        )
        .unwrap_err();
    assert_eq!(
        errors::invalid_request_field(&error),
        Some("system_text.params.worker")
    );
    let legacy = catalog(
        json!({"preset": "worker", "system_text": {"preset": "broca", "params": {"worker": true}}}),
        &[],
        true,
    )
    .unwrap();
    assert_eq!(
        legacy["system_text"]["text"],
        catalog(preset_request("worker"), &[], true).unwrap()["system_text"]["text"]
    );
}

#[test]
fn call_presets_resolve_by_route_kind() {
    // A named preset applies on every route kind.
    for scoped in [false, true] {
        for preset in CatalogPreset::ALL {
            assert_eq!(
                resolve_caller_role(Some(preset.name()), scoped, false).unwrap(),
                CallerRole::from_preset(preset),
                "scoped={scoped}"
            );
            assert_eq!(
                CallerRole::from_preset(preset).has_bash_watch(),
                preset == CatalogPreset::Worker,
                "scoped={scoped} preset={preset:?}"
            );
            // A named preset outranks the plugins' worker flag.
            assert_eq!(
                resolve_caller_role(Some(preset.name()), scoped, true).unwrap(),
                CallerRole::from_preset(preset)
            );
        }
        // An unknown preset is refused by name on both route kinds.
        for unknown in ["main", "Worker", ""] {
            let error = resolve_caller_role(Some(unknown), scoped, false).unwrap_err();
            assert_eq!(errors::invalid_request_field(&error), Some("preset"));
            assert!(
                error.message.contains(&format!("{unknown:?}")),
                "{}",
                error.message
            );
        }
    }
    // No preset on an unscoped route: the named default, or the plugins'
    // worker flag, exactly as before presets existed.
    assert_eq!(UNSCOPED_DEFAULT_PRESET, CatalogPreset::Head);
    assert_eq!(
        resolve_caller_role(None, false, false).unwrap(),
        CallerRole::Head
    );
    assert_eq!(
        resolve_caller_role(None, false, true).unwrap(),
        CallerRole::Worker
    );
    assert!(
        resolve_caller_role(None, false, true)
            .unwrap()
            .has_bash_watch(),
        "legacy plugin workers have their own bash_watch tool"
    );
    // No preset on a scoped route: refused by name, whatever the flag.
    for flag in [false, true] {
        let error = resolve_caller_role(None, true, flag).unwrap_err();
        assert_eq!(error.code, errors::INVALID_REQUEST);
        assert_eq!(errors::invalid_request_field(&error), Some("preset"));
    }
    // Arguments never carry the role: admission refuses them as unserved.
    assert_eq!(
        errors::invalid_request_field(
            &admit_plain(
                &call("grep", json!({"pattern":"x", "preset": "worker"})),
                &[],
                true,
                "session",
                true
            )
            .unwrap_err()
        ),
        Some("preset")
    );
    // Through admission, the call's own `preset` member decides.
    let with_preset = |preset: Option<&str>| {
        let mut request = call("safety", json!({"op":"list"}));
        request.preset = preset.map(str::to_string);
        request
    };
    assert_eq!(
        admit(&with_preset(None), false, &[], true, "session", true).unwrap(),
        CallerRole::Head
    );
    assert_eq!(
        admit(
            &with_preset(Some("worker")),
            true,
            &[],
            true,
            "session",
            true
        )
        .unwrap(),
        CallerRole::Worker
    );
    assert_eq!(
        errors::invalid_request_field(
            &admit(&with_preset(None), true, &[], true, "session", true).unwrap_err()
        ),
        Some("preset")
    );
    assert_eq!(
        errors::invalid_request_field(
            &admit(
                &with_preset(Some("main")),
                false,
                &[],
                true,
                "session",
                true
            )
            .unwrap_err()
        ),
        Some("preset")
    );
    let error = admit(
        &with_preset(Some("reader")),
        false,
        &[],
        true,
        "session",
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, errors::UNKNOWN_TOOL);
    assert_eq!(error.detail.unwrap()["preset"], "reader");
    for preset in CatalogPreset::ALL {
        let role = CallerRole::from_preset(preset);
        assert_eq!(role.is_worker(), preset == CatalogPreset::Worker);
    }
}

#[test]
fn log_capture_scoped_presetless_call_and_suppression() {
    let _serial = SCOPED_PRESET_REFUSAL_TEST_LOCK.lock().unwrap();
    let call = call("status", json!({}));
    let session = format!("preset-refusal-test-{}", std::process::id());
    let root = std::env::temp_dir().join(format!("preset-refusal-test-{}", std::process::id()));
    let channel = 42;
    let start = Instant::now();
    let (_, lines) = crate::logging::capture_log_lines(|| {
        for second in 0..5 {
            let error = admit_on_route_at(
                &call,
                true,
                &[],
                true,
                &session,
                true,
                &root,
                channel,
                start + Duration::from_secs(second),
                false,
            )
            .unwrap_err();
            assert_eq!(errors::invalid_request_field(&error), Some("preset"));
        }
        let error = admit_on_route_at(
            &call,
            true,
            &[],
            true,
            &session,
            true,
            &root,
            channel,
            start + SCOPED_PRESET_REFUSAL_WINDOW,
            false,
        )
        .unwrap_err();
        assert_eq!(errors::invalid_request_field(&error), Some("preset"));
    });

    let root = root.display().to_string();
    assert_eq!(lines.len(), 3, "captured warning lines: {lines:?}");
    let refusal = format!(
            "tool call refused: scoped route without preset tool=status session={session} root={root} channel={channel}"
        );
    assert!(lines[0].ends_with(&refusal), "{}", lines[0]);
    assert!(
        lines[1].ends_with(&format!(
            "tool call refusals suppressed=4 session={session} root={root}"
        )),
        "{}",
        lines[1]
    );
    assert!(lines[2].ends_with(&refusal), "{}", lines[2]);
}

#[test]
fn scoped_preset_refusal_state_stays_bounded_for_distinct_sessions() {
    let _serial = SCOPED_PRESET_REFUSAL_TEST_LOCK.lock().unwrap();
    let root = std::env::temp_dir().join(format!("preset-refusal-cap-{}", std::process::id()));
    let now = Instant::now();
    let (_, lines) = crate::logging::capture_log_lines(|| {
        for index in 0..(SCOPED_PRESET_REFUSAL_STATE_LIMIT + 100) {
            log_scoped_preset_refusal_at(
                &format!("preset-refusal-cap-{index}"),
                &root,
                42,
                "status",
                now,
            );
        }
    });
    assert_eq!(lines.len(), SCOPED_PRESET_REFUSAL_STATE_LIMIT + 100);
    let refusals = SCOPED_PRESET_REFUSALS.lock().unwrap();
    assert!(
        refusals.len() <= SCOPED_PRESET_REFUSAL_STATE_LIMIT,
        "refusal log state grew to {} entries",
        refusals.len()
    );
}

#[test]
fn a_reader_call_is_refused_every_tool_outside_its_preset() {
    let admit_reader = |name: &str, arguments: Value| {
        admit_as(
            &call(name, arguments),
            &[],
            true,
            "session",
            true,
            CallerRole::Reader,
            false,
        )
    };
    for (name, arguments) in [
        ("bash", json!({"command": "true"})),
        ("write", json!({})),
        ("edit", json!({})),
        ("delete", json!({})),
        ("move", json!({})),
    ] {
        let error = admit_reader(name, arguments).unwrap_err();
        assert_eq!(error.code, errors::UNKNOWN_TOOL, "{name}");
        assert_eq!(error.detail.as_ref().unwrap()["tool"], name);
        assert_eq!(error.detail.as_ref().unwrap()["preset"], "reader");
    }
    assert!(admit_reader("grep", json!({"pattern": "x"})).is_ok());
    // The same tools stay admitted for every other role.
    for role in [CallerRole::Head, CallerRole::Worker] {
        assert!(admit_as(
            &call("safety", json!({"op":"list"})),
            &[],
            true,
            "session",
            true,
            role,
            false
        )
        .is_ok());
    }
}

/// Every worker-specific behaviour in the core reads
/// `CallerRole::is_worker`, so driving `CallerRole::Worker` through each
/// one must change it, and `Head` must leave the primary wording.
#[test]
fn bash_caller_role_worker_drives_the_worker_behaviours() {
    use crate::commands::bash_orchestrate as orchestrate;
    for role in [CallerRole::Head, CallerRole::Worker] {
        let worker = role.is_worker();
        assert_eq!(
            orchestrate::blocking_wait_cap_ms(true, 1_800_000),
            Some(1_800_000),
            "{role:?} wait cap"
        );
        let promotion = orchestrate::format_promotion_message(
            "bash-1",
            None,
            15_000,
            worker,
            role.has_bash_watch(),
        );
        assert_eq!(promotion.contains("won't wake you"), worker, "{promotion}");
        assert_eq!(
            promotion.contains("completion reminder"),
            !worker,
            "{promotion}"
        );
        let launch =
            orchestrate::format_background_launch("bash-1", false, worker, role.has_bash_watch());
        assert_eq!(launch.contains("completion reminder"), !worker, "{launch}");
        let status_context = crate::subc_format::FormatContext {
            worker_session: worker,
            bash_watch_available: Some(role.has_bash_watch()),
            ..Default::default()
        };
        let status_text = crate::subc_format::format_response_with_context(
            "bash_status",
            &crate::protocol::Response::success(
                "status",
                json!({"task_id": "bash-1", "status": "running", "mode": "pipes"}),
            ),
            &status_context,
        );
        assert_eq!(
            status_text.contains("bash_watch"),
            role.has_bash_watch(),
            "{role:?}: {status_text}"
        );
        let deadline = crate::tools_test_support::kill_deadline_sentence(
            Some(crate::bash_background::registry::HardKillDeadline {
                limit_ms: 1_800_000,
                source: crate::bash_background::registry::HardKillSource::Default,
            }),
            0,
            worker,
        );
        assert_eq!(
            deadline.contains("each wait you make"),
            worker,
            "{deadline}"
        );
        let mut text = String::new();
        crate::response_finalize::append_repeat_breaker_reminder(
            &mut text,
            "session",
            &crate::response_finalize::repeat_breaker::RepeatIntervention {
                tool: "bash".into(),
                count: 10,
                span: std::time::Duration::from_secs(60),
                outputs_identical: true,
            },
            worker,
            role.has_bash_watch(),
        );
        assert_eq!(text.contains("bash_watch"), worker, "{text}");
        assert_eq!(
            text.contains("end the turn") || text.contains("turn must end"),
            !worker,
            "{text}"
        );
    }
}

#[test]
fn scope_stamps_carrying_flow_id_decode_in_a_route_bind() {
    // `ScopeAttributes` refuses unknown fields, so a reader on an older
    // subc-protocol would refuse a stamp naming a flow. Prefrontal starts
    // sending `flow_id` only once every reader decodes it.
    let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
        "owner": {"kind": "direct"},
        "ref": "scope-ref",
        "scope_epoch": 3,
        "kind": "worker",
        "attributes": {"agent_id": "agent", "delegates": true, "flow_id": "flow-1"},
        "owner_authorized": true,
    }))
    .unwrap();
    assert_eq!(stamp.attributes.flow_id.as_deref(), Some("flow-1"));
    let bind = {
        let mut bind =
            serde_json::to_value(subc_protocol::session::ModuleControlRequest::RouteBind {
                route_channel: 1,
                epoch: 1,
                target: subc_protocol::RouteTarget::ToolProvider {
                    module_id: "aft".into(),
                },
                identity: subc_protocol::BindIdentity::new("runner", "session"),
                principal: Some(subc_protocol::Principal::Direct),
                consumer_capabilities: None,
                admission_facts: Default::default(),
                scope: Some(stamp.clone()),
                role_versions: None,
                call_mode: None,
            })
            .unwrap();
        bind["identity"]["project_root"] = serde_json::json!("/tmp/project");

        bind
    };
    let decoded: subc_protocol::session::ModuleControlRequest =
        serde_json::from_slice(&serde_json::to_vec(&bind).unwrap()).unwrap();
    let subc_protocol::session::ModuleControlRequest::RouteBind { scope, .. } = decoded else {
        panic!("expected a route bind");
    };
    assert_eq!(scope, Some(stamp));
}

#[test]
fn presentation_and_nested_description_edits_do_not_move_schema_pins() {
    let mut raw: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/subc_tool_schemas.json"
    )))
    .unwrap();
    let raw_bash_digest = schema_digest(&raw["bash"]).unwrap();
    let served = tools(&[], true)
        .into_iter()
        .find(|tool| tool.name == "bash")
        .unwrap();
    assert_ne!(raw_bash_digest, served.schema_digest);
    let mut changed = served.input_schema.clone();
    changed["properties"]["command"]["description"] = json!("different nested prose");
    assert_eq!(schema_digest(&changed).unwrap(), served.schema_digest);
    assert_eq!(
        structural_schema(&changed),
        structural_schema(&served.input_schema)
    );
    raw["bash"]["description"] = json!("different top-level prose");
    assert_eq!(schema_digest(&raw["bash"]).unwrap(), raw_bash_digest);
    assert!(served.input_schema["properties"]["description"].is_object());
}

#[test]
fn v1_refusal_precedence_and_served_arguments() {
    for name in ["bash_status", "bash_kill", "bash_write"] {
        let disabled = vec![name.into()];
        for arguments in [
            json!({"task_id": "task"}),
            json!({"taskId": "task"}),
            json!({"taskId": "task", "task_id": "task"}),
        ] {
            assert_eq!(
                admit_plain(&call(name, arguments), &disabled, true, "session", true)
                    .unwrap_err()
                    .code,
                "tool_disabled"
            );
        }
    }
    for name in [
        "configure",
        "undo_preview",
        "bash_drain_completions",
        "aft_zoom",
        "missing",
    ] {
        assert_eq!(
            admit_plain(&call(name, json!({})), &[], true, "session", true)
                .unwrap_err()
                .code,
            "unknown_tool"
        );
    }
    for name in ["bash", "powershell"] {
        assert_eq!(
            errors::invalid_request_field(
                &admit_plain(
                    &call(name, json!({"command": "echo x"})),
                    &[],
                    true,
                    "",
                    true
                )
                .unwrap_err()
            ),
            Some("session")
        );
        // A route without a daemon scope stamp still runs plain calls.
        let mut arguments = json!({"command": "echo x"});
        if name == "bash" {
            arguments["description"] = json!("Print the requested test output");
        }
        assert!(admit_plain(&call(name, arguments), &[], true, "session", true).is_ok());
    }
    for key in [
        "foreground_orchestrate",
        "block_to_completion",
        "shell",
        "unknown",
    ] {
        let mut arguments = json!({"command": "echo x"});
        arguments[key] = if key == "shell" {
            json!("powershell")
        } else {
            json!(true)
        };
        assert_eq!(
            errors::invalid_request_field(
                &admit_plain(&call("bash", arguments), &[], true, "session", true).unwrap_err()
            ),
            Some(key)
        );
    }
    for arguments in [
        json!({}),
        json!({"command": 1}),
        json!({"command": "echo", "description": "Print the requested test output", "timeout": 0}),
        json!({"command": "echo", "description": "Print the requested test output", "ptyRows": 61}),
    ] {
        assert_eq!(
            admit_plain(&call("bash", arguments), &[], true, "session", true)
                .unwrap_err()
                .code,
            "invalid_request"
        );
    }
    assert!(admit_plain(
            &call("bash", json!({"command": "echo", "description": "Print the requested test output", "wait": true})),
            &[],
            true,
            "session",
            true
        )
        .is_ok());
    assert_eq!(
        admit_plain(
            &call("powershell", json!({"command": "echo"})),
            &[],
            false,
            "session",
            true
        )
        .unwrap_err()
        .code,
        "tool_unavailable"
    );
    assert_eq!(
        admit_plain(
            &call("bash", json!({"command": "echo", "sandbox": "host"})),
            &[],
            true,
            "session",
            false
        )
        .unwrap_err()
        .code,
        "capability_not_admitted"
    );
    let schema = tools(&[], true)
        .into_iter()
        .find(|tool| tool.name == "bash")
        .unwrap();
    for (digest, semantics, expected) in [
        (schema.schema_digest.as_str(), 3, None),
        (
            "0000000000000000000000000000000000000000000000000000000000000000",
            3,
            Some("tool_schema_changed"),
        ),
        (
            schema.schema_digest.as_str(),
            1,
            Some("tool_semantics_changed"),
        ),
    ] {
        let mut request = call(
            "bash",
            json!({"command": "echo", "description": "Print the requested test output"}),
        );
        request.schema_pin = Some(SchemaPin::new("bash", digest, semantics).encode().unwrap());
        let result = admit_plain(&request, &[], true, "session", true);
        match expected {
            Some(code) => assert_eq!(result.unwrap_err().code, code),
            None => assert!(result.is_ok()),
        }
    }
}
