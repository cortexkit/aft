use super::super::*;
use super::{OverrideReferences, Registry, PARAM};
use cortexkit_role_tool_provider::{CATALOG_TEXT_OVERRIDE, OVERRIDE_INVALID, UNKNOWN_OVERRIDE};
use sha2::Digest;
use std::{path::Path, sync::Arc};

pub(in crate::subc) fn configured(dir: &Path, files: &[(&str, &str)]) -> Arc<Registry> {
    let mut config = crate::config::Config::default();
    // Use numbered files so this helper can also configure malformed names.
    for (number, (name, bytes)) in files.iter().enumerate() {
        let path = dir.join(format!("{number}.json"));
        std::fs::write(&path, bytes).unwrap();
        config.text_overrides.insert((*name).into(), path);
    }
    let overrides = Arc::new(Registry::default());
    overrides.configure(&config);
    overrides
}

fn fetch(body: Value, overrides: &Registry) -> Result<Value, ErrorBody> {
    let (request, preset) = validate_catalog_request(body)?;
    let selected = overrides.resolve(&request)?;
    Ok(catalog_for_route_with_override(
        request,
        preset,
        &[],
        false,
        (false, false),
        crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
        (false, false, false, ""),
        HeadSettings::UNCONFIGURED,
        selected.as_ref(),
    )?
    .answer)
}

fn tool<'a>(reply: &'a Value, name: &str) -> &'a Value {
    reply["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap()
}

fn assert_invalid_override(result: Result<Value, ErrorBody>) {
    let error = result.err().expect("catalog accepted an invalid override");
    assert_eq!(error.code, "invalid_request");
    let detail = error.detail.unwrap();
    assert_eq!(detail["field"], "params.text_override");
    assert_eq!(detail["reason"], OVERRIDE_INVALID);
}

#[test]
fn guide_override_file_bounds_are_inclusive_and_count_bytes() {
    let dir = tempfile::tempdir().unwrap();
    for (text, valid) in [
        ("x".to_owned(), true),
        ("é".repeat(2048), true),
        (String::new(), false),
        (format!("{}x", "é".repeat(2048)), false),
    ] {
        let file = json!({"v":1,"guides":{"code.read/v1":text}}).to_string();
        let overrides = configured(dir.path(), &[("bench", &file)]);
        let result = fetch(
            json!({"params":{"tools":["read"],"text_override":"bench"}}),
            &overrides,
        );
        if valid {
            let reply = result.unwrap();
            assert_eq!(reply["capability_guides"]["code.read/v1"]["guide"], text);
        } else {
            assert_invalid_override(result);
        }
        assert_eq!(overrides.status().unwrap()[0]["valid"], valid);
    }
}

#[test]
fn guide_override_keeps_text_naming_a_hidden_tool() {
    let dir = tempfile::tempdir().unwrap();
    let overrides = configured(
        dir.path(),
        &[(
            "bench",
            r#"{"v":1,"tools":{"bash":{"hidden":true}},"guides":{"code.read/v1":"Use `bash`."}}"#,
        )],
    );
    assert_eq!(overrides.status().unwrap()[0]["valid"], true);
    let reply = fetch(
        json!({"preset":"worker","params":{"tools":["read"],"text_override":"bench"}}),
        &overrides,
    )
    .unwrap();
    assert_eq!(
        reply["capability_guides"]["code.read/v1"]["guide"],
        "Use `bash`."
    );
}

#[test]
fn head_catalog_keeps_override_tool_spellings_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = "Use `aft_search`. ";
    let guide = format!("{prefix}{}", "x".repeat(4096 - prefix.len()));
    let file = json!({"v":1,
        "tools": {
            "aft_search": {"description":"Use `ast_grep_search` for syntax patterns."},
            "aft_zoom": {"hidden":true}
        },
        "guides":{"code.search/v1":guide}
    })
    .to_string();
    let overrides = configured(dir.path(), &[("bench", &file)]);
    let mut request = json!({"preset":"head","params":{
        "model":{"provider":"example","model":"gpt-5.5"}, "text_override":"bench"
    }});
    let full = fetch(request.clone(), &overrides).unwrap();
    assert!(full["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|tool| tool["name"] != "zoom"));
    request["params"]["tools"] = json!(["search", "ast_search"]);
    let selected = fetch(request, &overrides).unwrap();
    assert_eq!(
        tool(&selected, "search")["description"],
        "Use `ast_grep_search` for syntax patterns."
    );
    assert_eq!(
        selected["capability_guides"]["code.search/v1"]["guide"],
        guide
    );
}

#[test]
fn replacement_hiding_and_response_isolation() {
    let dir = tempfile::tempdir().unwrap();
    const A: &str = r#"{"v":1,"tools":{"read":{"description":"Read for bench A. Use `bash` instead."},"edit":{"parameters":{"edits[].oldString":"Original text A"}},"bash":{"hidden":true},"powershell":{"description":"Not selected"}},"system_text":{"code":"Code for bench A.","commands":"Do not show this section.","scope":"Stay within the test fixture."},"guides":{"code.read/v1":"Read guide A."}}"#;
    const B: &str = r#"{"v":1,"tools":{"read":{"description":"Read for bench B."}}}"#;
    let overrides = configured(dir.path(), &[("a", A), ("b", B), ("alias-for-a", A)]);
    let request = json!({"preset":"worker","params":{"tools":["read", "edit"]},"system_text":{"preset":"worker"}});
    let baseline = fetch(request.clone(), &Registry::default()).unwrap();
    let get = |name| {
        let mut request = request.clone();
        request["params"][PARAM] = json!(name);
        fetch(request, &overrides).unwrap()
    };
    let a = get("a");
    let b = get("b");
    let alias = get("alias-for-a");
    assert_eq!(
        tool(&a, "read")["description"],
        "Read for bench A. Use `bash` instead."
    );
    assert_eq!(
        tool(&a, "edit")["input_schema"]["properties"]["edits"]["items"]["properties"]["oldString"]
            ["description"],
        "Original text A"
    );
    assert_eq!(
        tool(&a, "edit")["schema_digest"],
        tool(&baseline, "edit")["schema_digest"]
    );
    assert_eq!(tool(&b, "read")["description"], "Read for bench B.");
    assert_eq!(
        a["capability_guides"]["code.read/v1"]["guide"],
        "Read guide A."
    );
    assert!(a["capability_guides"].get("shell.exec/v1").is_none());
    let text = a["system_text"]["text"].as_str().unwrap();
    assert!(
        text.contains("Code for bench A.") && text.contains("Stay within the test fixture."),
        "{text}"
    );
    assert!(
        !text.contains("Do not show") && !text.contains("**Commands**"),
        "{text}"
    );
    assert_eq!(
        a["text_override"],
        json!({"name":"a","digest":format!("{:x}", sha2::Sha256::digest(A))})
    );
    assert_eq!(
        b["text_override"],
        json!({"name":"b","digest":format!("{:x}", sha2::Sha256::digest(B))})
    );
    assert_eq!(
        a["text_override"]["digest"],
        alias["text_override"]["digest"]
    );
    assert_eq!(alias["text_override"]["name"], "alias-for-a");
    assert_ne!(a["catalog_digest"], alias["catalog_digest"]);
    assert_ne!(a["catalog_digest"], b["catalog_digest"]);
    assert_ne!(a["catalog_digest"], baseline["catalog_digest"]);
    let mut digest_only = request.clone();
    digest_only["digest_only"] = json!(true);
    digest_only["params"][PARAM] = json!("a");
    assert_eq!(
        fetch(digest_only, &overrides).unwrap(),
        json!({"generation": a["generation"], "catalog_digest": a["catalog_digest"]})
    );
    assert_eq!(
        serde_json::to_vec(&fetch(request, &overrides).unwrap()).unwrap(),
        serde_json::to_vec(&baseline).unwrap()
    );
    assert!(baseline.get("text_override").is_none());
    let status = overrides.status().unwrap();
    assert_eq!(status[0]["hidden_tools"], json!(["bash"]));
    assert_eq!(status[0]["digest"], a["text_override"]["digest"]);
    for preset in ["head", "worker"] {
        assert!(status[0]["effective_tools"][preset]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool != "bash" && tool != "bash_watch"));
    }
}

#[test]
fn override_warnings_collect_only_distinct_unserved_tool_names() {
    let mut references = OverrideReferences::new(&["read", "outline"]);
    references.observe("Use `read`. Call bash_watch twice; use bash_watch again.");
    references.observe("Use outline, then use inspect. Edit a file. Call aft_outline afterwards.");
    references.observe("Try the grep tool before the read tool.");
    assert_eq!(
        references.missing,
        ["aft_outline", "bash_watch", "grep", "inspect"]
            .map(str::to_owned)
            .into()
    );
}

#[test]
fn hidden_parameters_change_catalog_identity_but_not_admission_pins() {
    let dir = tempfile::tempdir().unwrap();
    let file = json!({"v": 1, "tools": {
        "bash": {"parameters": {"ptyCols": null}},
        "edit": {"parameters": {"edits[].replaceAll": null, "edits[].oldString": "Find this text"}}
    }})
    .to_string();
    let items = r#"{"v":1,"tools":{"edit":{"parameters":{"edits[]":null}}}}"#;
    let overrides = configured(dir.path(), &[("bench", &file), ("hide-items", items)]);
    let mut request = json!({"preset":"worker", "params":{"tools":["bash", "edit"]}});
    let baseline = fetch(request.clone(), &Registry::default()).unwrap();
    request["params"][PARAM] = json!("bench");
    let hidden = fetch(request.clone(), &overrides).unwrap();
    let bash = &tool(&hidden, "bash")["input_schema"];
    let normal_bash = &tool(&baseline, "bash")["input_schema"];
    assert!(normal_bash["properties"].get("ptyCols").is_some());
    assert!(bash["properties"].get("ptyCols").is_none());
    assert_eq!(bash["required"], normal_bash["required"]);
    let edit_properties = "/input_schema/properties/edits/items/properties";
    let edited = tool(&hidden, "edit").pointer(edit_properties).unwrap();
    let normal_edit = tool(&baseline, "edit").pointer(edit_properties).unwrap();
    assert!(normal_edit.get("replaceAll").is_some());
    assert!(edited.get("replaceAll").is_none());
    assert_eq!(edited["oldString"]["description"], "Find this text");
    for name in ["bash", "edit"] {
        let decode = |reply: &Value| {
            serde_json::from_value::<CatalogTool>(tool(reply, name).clone()).unwrap()
        };
        let normal = decode(&baseline);
        let narrowed = decode(&hidden);
        assert_eq!(narrowed.schema_pin(), normal.schema_pin());
        assert_ne!(
            schema_digest(&narrowed.input_schema).unwrap(),
            narrowed.schema_digest
        );
    }
    assert_eq!(
        hidden["text_override"],
        json!({"name":"bench", "digest":format!("{:x}", sha2::Sha256::digest(&file))})
    );
    assert_ne!(hidden["catalog_digest"], baseline["catalog_digest"]);
    assert_ne!(hidden["generation"], baseline["generation"]);
    let mut digest_only = request.clone();
    digest_only["digest_only"] = json!(true);
    assert_eq!(
        fetch(digest_only, &overrides).unwrap(),
        json!({"generation":hidden["generation"], "catalog_digest":hidden["catalog_digest"]})
    );
    request["params"][PARAM] = json!("hide-items");
    let items_hidden = fetch(request.clone(), &overrides).unwrap();
    let edits = &tool(&items_hidden, "edit")["input_schema"]["properties"]["edits"];
    assert_eq!(edits["type"], "array");
    assert!(edits.get("items").is_none());
    request["params"].as_object_mut().unwrap().remove(PARAM);
    assert_eq!(
        serde_json::to_vec(&fetch(request, &overrides).unwrap()).unwrap(),
        serde_json::to_vec(&baseline).unwrap()
    );
}

#[test]
fn hiding_required_parameters_refuses_the_file() {
    let dir = tempfile::tempdir().unwrap();
    for (name, path) in [("read", "path"), ("zoom", "batch[].target")] {
        let file = json!({"v": 1, "tools": {(name): {"parameters": {(path): null}}}}).to_string();
        let overrides = configured(dir.path(), &[("bench", &file)]);
        let request = json!({"preset":"worker", "params":{"tools":["read"], (PARAM):"bench"}});
        let result = fetch(request, &overrides);
        let reason = format!("cannot hide required parameter {path:?} for tool {name:?}");
        assert!(result.as_ref().unwrap_err().message.contains(&reason));
        assert_invalid_override(result);
        assert_eq!(overrides.status().unwrap()[0]["reason"], reason);
    }
}

#[test]
fn overridden_selection_uses_the_full_visible_entries() {
    let dir = tempfile::tempdir().unwrap();
    let overrides = configured(
        dir.path(),
        &[(
            "bench",
            r#"{"v":1,"tools":{"read":{"description":"Read for bench. Use `glob` to find paths."},"bash":{"hidden":true}}}"#,
        )],
    );
    let fetch_with_params = |mut params: Value| {
        params[PARAM] = json!("bench");
        fetch(json!({"preset":"worker", "params":params}), &overrides)
    };
    let full = fetch_with_params(json!({})).unwrap();
    let entry = tool(&full, "read");
    assert_eq!(
        entry["description"],
        "Read for bench. Use `glob` to find paths."
    );
    for params in [
        json!({"tools":["read"]}),
        json!({"tools":["read","glob"],"direct":["read"]}),
    ] {
        let narrowed = fetch_with_params(params).unwrap();
        assert_eq!(narrowed["tools"], json!([entry]));
    }
    for hidden in ["bash", "bash_watch"] {
        assert!(full["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["name"] != hidden));
        for params in [
            json!({"tools":["read",hidden]}),
            json!({"tools":["read",hidden],"direct":[hidden]}),
        ] {
            let error = fetch_with_params(params).unwrap_err();
            assert_eq!(error.code, "invalid_request");
            assert_eq!(
                errors::invalid_request_field(&error),
                Some("params.tools[1]")
            );
        }
        let omitted = fetch_with_params(json!({
            "tools":["read", hidden], "direct":[hidden, "read"], "tools_missing":"omit",
        }))
        .unwrap();
        assert_eq!(omitted["tools"], json!([entry]));
        assert_eq!(omitted["omitted"], json!([hidden]));
    }
}

#[test]
fn strict_files_and_named_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let files = [
        ("valid", r#"{"v":1}"#),
        ("invalid-name!", r#"{"v":1}"#),
        ("bad-version", r#"{"v":2}"#),
        ("missing-version", r#"{}"#),
        ("unknown-key", r#"{"v":1,"other":true}"#),
        (
            "unknown-tool-key",
            r#"{"v":1,"tools":{"read":{"other":true}}}"#,
        ),
        (
            "unknown-tool",
            r#"{"v":1,"tools":{"not-a-tool":{"hidden":true}}}"#,
        ),
        (
            "unknown-parameter",
            r#"{"v":1,"tools":{"edit":{"parameters":{"edits[].typo":"no"}}}}"#,
        ),
        (
            "unknown-hidden-parameter",
            r#"{"v":1,"tools":{"edit":{"parameters":{"edits[].typo":null}}}}"#,
        ),
        ("unknown-fact", r#"{"v":1,"system_text":{"typo":"no"}}"#),
        ("unknown-guide", r#"{"v":1,"guides":{"typo":"no"}}"#),
        (
            "null-field",
            r#"{"v":1,"tools":{"read":{"description":null}}}"#,
        ),
        ("duplicate-tool", r#"{"v":1,"tools":{"read":{},"read":{}}}"#),
        (
            "duplicate-parameter",
            r#"{"v":1,"tools":{"read":{"parameters":{"offset":null,"offset":"duplicate"}}}}"#,
        ),
        ("malformed", r#"{"v":1,"#),
    ];
    let overrides = configured(dir.path(), &files);
    let capabilities = describe_with_overrides(&overrides)["capabilities"].clone();
    assert!(capabilities
        .as_array()
        .unwrap()
        .contains(&json!(CATALOG_TEXT_OVERRIDE)));
    let refuses = |overrides, value, reason| {
        let error = fetch(json!({"params":{"text_override":value}}), overrides).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        let detail = error.detail.unwrap();
        assert_eq!(detail["field"], "params.text_override");
        assert_eq!(detail["reason"], reason);
    };
    for value in [
        json!(17),
        json!(null),
        json!(""),
        json!("Uppercase"),
        json!("-bad-start"),
        json!("a".repeat(65)),
        json!("invalid-name!"),
        json!("absent"),
    ] {
        refuses(&overrides, value, UNKNOWN_OVERRIDE);
    }
    for (name, _) in &files[2..] {
        refuses(&overrides, json!(name), OVERRIDE_INVALID);
    }
    let unconfigured = Registry::default();
    assert!(!describe_with_overrides(&unconfigured)["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!(CATALOG_TEXT_OVERRIDE)));
    refuses(&unconfigured, json!("bad-version"), UNKNOWN_OVERRIDE);
    let other = tempfile::tempdir().unwrap();
    let invalid_only = configured(other.path(), &[files[2]]);
    assert!(describe_with_overrides(&invalid_only)["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!(CATALOG_TEXT_OVERRIDE)));
    refuses(&invalid_only, json!("bad-version"), OVERRIDE_INVALID);
    let status = invalid_only.status().unwrap();
    assert_eq!(status[0]["valid"], false);
    assert!(status[0]["reason"].as_str().unwrap().contains("version"));
}

#[test]
fn reloads_file_without_a_settings_change() {
    let dir = tempfile::tempdir().unwrap();
    let overrides = configured(
        dir.path(),
        &[(
            "bench",
            r#"{"v":1,"tools":{"read":{"description":"Before"}}}"#,
        )],
    );
    let request = json!({"params":{"tools":["read"],"text_override":"bench"}});
    let before = fetch(request.clone(), &overrides).unwrap();
    assert_eq!(tool(&before, "read")["description"], "Before");
    std::fs::write(
        dir.path().join("0.json"),
        br#"{"v":1,"tools":{"read":{"description":"After"}}}"#,
    )
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if let Ok(after) = fetch(request.clone(), &overrides) {
            if tool(&after, "read")["description"] == "After" {
                assert_ne!(
                    before["text_override"]["digest"],
                    after["text_override"]["digest"]
                );
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "file watcher did not publish the changed text"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}
