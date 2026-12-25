use aft::list_envelope::{derive_wire_key, render_trailer, ListEnvelope, Reason, Total, Unit};
use aft::ndjson_text::build_ndjson_text;
use aft::protocol::Response;
use aft::subc_format::{format_response_with_context, FormatContext};
use aft_index::list_surfaces::search::{
    attach_projected_search_envelope, SEARCH_COMMAND, SEARCH_LIST_ID, SEARCH_WIRE_KEY,
};
use serde_json::{json, Value};

fn fixture_search_envelope(
    shown: usize,
    more_available: bool,
    engine_capped: bool,
) -> Option<ListEnvelope> {
    if !more_available && !engine_capped {
        return None;
    }
    let mut causes = Vec::new();
    if engine_capped {
        causes.push(Reason::Budget);
    }
    if more_available {
        causes.push(Reason::Cap);
    }
    Some(ListEnvelope::new(
        shown,
        Total::AtLeast(if more_available { shown + 1 } else { shown }),
        if engine_capped {
            Unit::Results
        } else {
            Unit::RankedResults
        },
        causes,
        &["offset", "topK", "path", "includeTests"],
    ))
}

fn attach_fixture_search_envelope(
    map: &mut serde_json::Map<String, Value>,
    shown: usize,
    more_available: bool,
    engine_capped: bool,
) {
    if let Some(envelope) = fixture_search_envelope(shown, more_available, engine_capped) {
        attach_projected_search_envelope(map, &envelope);
    }
}

fn load_fixture(name: &str) -> Value {
    let path = format!(
        "{}/tests/fixtures/search/{name}.json",
        crate::test_helpers::manifest_dir().display()
    );
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read fixture at {path}: {err}"));
    serde_json::from_str(&content)
        .unwrap_or_else(|err| panic!("failed to parse JSON from {path}: {err}"))
}

fn assert_no_bare_list_envelope(val: &Value) {
    match val {
        Value::Object(map) => {
            assert!(
                !map.contains_key("list_envelope"),
                "found forbidden bare key 'list_envelope'"
            );
            for v in map.values() {
                assert_no_bare_list_envelope(v);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                assert_no_bare_list_envelope(v);
            }
        }
        _ => {}
    }
}

#[test]
fn subc_format_search_more_available_only_suppresses_legacy_and_renders_trailer() {
    let mut data = json!({
        "text": "Found 10 result(s). More results available; raise topK to see more.",
        "results": (0..10).map(|i| json!({ "file": format!("src/{i}.rs") })).collect::<Vec<_>>(),
        "more_available": true,
        "engine_capped": false,
    });
    attach_fixture_search_envelope(data.as_object_mut().unwrap(), 10, true, false);

    let resp = Response {
        id: "1".into(),
        success: true,
        data,
        notices: Default::default(),
    };
    let ctx = FormatContext::default();
    let formatted = format_response_with_context(SEARCH_COMMAND, &resp, &ctx);

    assert!(
        formatted.contains(
            "shown 10 of ≥11 ranked results (cap) · narrow: offset, topK, path, includeTests"
        ),
        "expected trailer in formatted output: {formatted}"
    );
    // Legacy honesty notes must be suppressed
    assert!(
        !formatted.contains("more results available"),
        "legacy 'more results available' should be suppressed: {formatted}"
    );
    assert!(
        !formatted.contains("enumeration capped"),
        "legacy 'enumeration capped' should be suppressed: {formatted}"
    );
}

#[test]
fn subc_format_search_engine_capped_only_suppresses_legacy_and_renders_trailer() {
    let mut data = json!({
        "text": "Found 10 result(s).",
        "results": (0..10).map(|i| json!({ "file": format!("src/{i}.rs") })).collect::<Vec<_>>(),
        "more_available": false,
        "engine_capped": true,
    });
    attach_fixture_search_envelope(data.as_object_mut().unwrap(), 10, false, true);

    let resp = Response {
        id: "2".into(),
        success: true,
        data,
        notices: Default::default(),
    };
    let ctx = FormatContext::default();
    let formatted = format_response_with_context(SEARCH_COMMAND, &resp, &ctx);

    assert!(
        formatted.contains(
            "shown 10 of ≥10 results (budget) · narrow: offset, topK, path, includeTests"
        ),
        "expected trailer in formatted output: {formatted}"
    );
    assert!(!formatted.contains("more results available"));
    assert!(!formatted.contains("enumeration capped"));
}

#[test]
fn subc_format_search_both_flags_preserves_status_text_and_json_markers() {
    // Acceptance criteria:
    // `fully_degraded` and `complete:false` asserted present as unchanged status text;
    // `more_available` and `engine_capped` retained in JSON.
    let mut data = json!({
        "text": "Found 10 result(s). More results available; raise topK to see more.",
        "results": (0..10).map(|i| json!({ "file": format!("src/{i}.rs") })).collect::<Vec<_>>(),
        "more_available": true,
        "engine_capped": true,
        "fully_degraded": true,
        "complete": false,
    });
    attach_fixture_search_envelope(data.as_object_mut().unwrap(), 10, true, true);

    // JSON flags must be retained
    assert_eq!(data["more_available"], true);
    assert_eq!(data["engine_capped"], true);
    assert_eq!(data["fully_degraded"], true);
    assert_eq!(data["complete"], false);

    let resp = Response {
        id: "3".into(),
        success: true,
        data: data.clone(),
        notices: Default::default(),
    };
    let ctx = FormatContext::default();
    let formatted = format_response_with_context(SEARCH_COMMAND, &resp, &ctx);

    // Trailer must be rendered
    assert!(
        formatted.contains(
            "shown 10 of ≥11 results (budget) · narrow: offset, topK, path, includeTests"
        ),
        "expected trailer: {formatted}"
    );
    // Legacy flags suppressed from note
    assert!(!formatted.contains("more results available"));
    assert!(!formatted.contains("enumeration capped"));
    // Status text preserved as unchanged
    assert!(
        formatted.contains("Search status: answered by a filesystem scan; partial/incomplete."),
        "status note must remain: {formatted}"
    );
}

#[test]
fn complete_4_result_answer_is_byte_identical_to_pre_spec_golden() {
    // Acceptance criteria:
    // A complete 4-result answer renders no trailer, serializes no envelope and stays byte-identical to its pre-spec golden.
    let golden_text = "Found 4 result(s).";
    let mut data = json!({
        "text": golden_text,
        "results": [
            { "file": "src/a.rs" },
            { "file": "src/b.rs" },
            { "file": "src/c.rs" },
            { "file": "src/d.rs" },
        ],
        "more_available": false,
        "engine_capped": false,
        "fully_degraded": false,
        "complete": true,
    });
    attach_fixture_search_envelope(data.as_object_mut().unwrap(), 4, false, false);

    // Envelope not present
    assert!(data.get("results_list_envelope").is_none());

    let resp = Response {
        id: "4".into(),
        success: true,
        data: data.clone(),
        notices: Default::default(),
    };
    let ctx = FormatContext::default();

    // subc format matches golden byte-for-byte
    let formatted_subc = format_response_with_context(SEARCH_COMMAND, &resp, &ctx);
    assert_eq!(formatted_subc, golden_text);

    // NDJSON text matches golden byte-for-byte
    let formatted_ndjson = build_ndjson_text(golden_text, &data, Some("payload.results"), false);
    assert_eq!(formatted_ndjson, golden_text);
}

#[test]
fn transport_parity_search_fixtures() {
    // Transport parity: every capped fixture is byte-equal across NDJSON and subc
    let fixtures = [
        ("more_available_only", 10, true, false, false, true),
        ("engine_capped_only", 10, false, true, false, true),
        ("both_flags_mixed", 10, true, true, true, false),
    ];

    for (name, _shown, _more_available, _engine_capped, fully_degraded, complete) in fixtures {
        let fixture_val = load_fixture(name);
        let data = fixture_val["data"].clone();

        let resp = Response {
            id: fixture_val["id"].as_str().unwrap().into(),
            success: true,
            data: data.clone(),
            notices: Default::default(),
        };
        let ctx = FormatContext::default();
        let subc_text = format_response_with_context(SEARCH_COMMAND, &resp, &ctx);

        let base_text = data["text"].as_str().unwrap();
        // If status note is present, ndjson applies it to base text
        let base_with_status = if fully_degraded || !complete {
            let mut notes = Vec::new();
            if fully_degraded {
                notes.push("answered by a filesystem scan");
            }
            if !complete {
                notes.push("partial/incomplete");
            }
            format!("{base_text}\nSearch status: {}.", notes.join("; "))
        } else {
            base_text.to_string()
        };

        let ndjson_text = build_ndjson_text(&base_with_status, &data, Some(SEARCH_LIST_ID), false);

        assert_eq!(
            subc_text, ndjson_text,
            "transport parity mismatch for fixture '{name}': subc=\n{subc_text}\nndjson=\n{ndjson_text}"
        );
    }
}

#[test]
fn envelope_schema_test_search_fixtures() {
    let fixtures = [
        ("more_available_only", Unit::RankedResults, "ranked results"),
        ("engine_capped_only", Unit::Results, "results"),
        ("both_flags_mixed", Unit::Results, "results"),
    ];

    for (name, unit, label) in fixtures {
        let val = load_fixture(name);
        let data = &val["data"];
        let env_val = &data[SEARCH_WIRE_KEY];

        // 1. Must parse into ListEnvelope
        let env: ListEnvelope = serde_json::from_value(env_val.clone())
            .unwrap_or_else(|err| panic!("fixture '{name}' envelope invalid: {err}"));

        // 2. reason == causes[0]
        assert_eq!(
            env.reason,
            Some(env.causes[0]),
            "fixture '{name}': reason must equal causes[0]"
        );

        // 3. causes in precedence order
        for i in 1..env.causes.len() {
            assert!(
                env.causes[i - 1].precedence() >= env.causes[i].precedence(),
                "fixture '{name}': causes must be in descending precedence"
            );
        }

        // 4. narrow order matches registered order
        assert_eq!(
            env.narrow,
            vec!["offset", "topK", "path", "includeTests"],
            "fixture '{name}': narrow order mismatch"
        );

        // 5. The wire envelope preserves the fixture's unit.
        assert_eq!(env.unit, unit, "fixture '{name}': wrong unit");
        assert_eq!(env_val["unit"], label);

        // 6. Trailer text unit word equals envelope.unit
        let trailer = render_trailer(&env).expect("trailer renders");
        let (prefix, _) = trailer.split_once(" (").expect("trailer reason");
        assert_eq!(
            prefix.splitn(5, ' ').nth(4),
            Some(label),
            "fixture '{name}': wrong trailer unit: {trailer}"
        );

        // 7. No top-level or nested bare 'list_envelope' key
        assert_no_bare_list_envelope(&val);

        // 8. Wire key derivable from registered list id
        let derived_key = derive_wire_key(SEARCH_LIST_ID, false);
        assert_eq!(derived_key, SEARCH_WIRE_KEY);
    }
}

#[test]
fn complete_fixture_from_disk_stays_byte_identical() {
    let val = load_fixture("complete_4_result");
    let data = &val["data"];
    assert!(
        data.get("results_list_envelope").is_none(),
        "complete fixture has no envelope"
    );

    let resp = Response {
        id: val["id"].as_str().unwrap().into(),
        success: true,
        data: data.clone(),
        notices: Default::default(),
    };
    let ctx = FormatContext::default();
    let formatted = format_response_with_context(SEARCH_COMMAND, &resp, &ctx);
    assert_eq!(formatted, "Found 4 result(s).");
}
