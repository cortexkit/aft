use super::*;
use serde_json::json;

/// One schema for each construct design 2.2 defines, written the way the
/// registry design's sketch writes it.
fn each_construct() -> Vec<(&'static str, Value)> {
    vec![
        ("null", json!({"type": "null"})),
        ("boolean", json!({"type": "boolean"})),
        (
            "integer",
            json!({"type": "integer", "min": -2147483648, "max": 2147483647}),
        ),
        (
            "decimal",
            json!({"type": "decimal", "min": 0, "max": 100, "scale": 2}),
        ),
        ("string", json!({"type": "string", "maxBytes": 8192})),
        ("string enum", json!({"type": "string", "enum": ["a", "b"]})),
        (
            "list",
            json!({"type": "list", "items": {"type": "string"}, "maxItems": 4}),
        ),
        (
            "record",
            json!({"type": "record", "fields": {
                "id": {"type": "string"},
                "count": {"type": "integer", "nullable": true, "optional": true}}}),
        ),
    ]
}

#[test]
fn every_construct_design_2_2_defines_is_accepted() {
    for (name, schema) in each_construct() {
        assert!(
            check_schema(&schema).is_ok(),
            "{name} construct must be accepted by the checker"
        );
    }
}

/// The other side of the same guard: a schema built from anything outside
/// design 2.2 must fail, so "accepts only design 2.2 constructs" is a
/// property the test can lose. Each entry is a construct the language
/// deliberately does not have.
#[test]
fn constructs_outside_design_2_2_are_refused() {
    let refused = [
        ("an unknown type name", json!({"type": "number"})),
        ("a union of two types", json!({"type": ["integer", "null"]})),
        ("a $ref reference", json!({"$ref": "#/definitions/thing"})),
        (
            "a top-level pattern",
            json!({"type": "string", "pattern": "^a+$"}),
        ),
        (
            "a regex constraint on the list",
            json!({"type": "list", "items": {"type": "string"}, "pattern": "x"}),
        ),
        (
            "a JSON Schema anyOf",
            json!({"anyOf": [{"type": "string"}]}),
        ),
        (
            "an array-form items",
            json!({"type": "list", "items": [{"type": "string"}]}),
        ),
        ("a bare schema without type", json!({"min": 0})),
        (
            "an integer carrying record fields (a union in disguise)",
            json!({"type": "integer", "fields": {"a": {"type": "string"}}}),
        ),
        (
            "a record carrying min/max",
            json!({"type": "record", "fields": {}, "min": 0}),
        ),
        (
            "a string carrying an integer bound",
            json!({"type": "string", "min": 0}),
        ),
        (
            "a nullable flag on the construct itself",
            json!({"type": "string", "nullable": true}),
        ),
        (
            "an unknown keyword",
            json!({"type": "string", "description": "a name"}),
        ),
        ("an empty enum", json!({"type": "string", "enum": []})),
        (
            "a duplicated enum member",
            json!({"type": "string", "enum": ["a", "a"]}),
        ),
        (
            "an inverted bound pair",
            json!({"type": "integer", "min": 5, "max": 4}),
        ),
        (
            "a decimal scale above 20",
            json!({"type": "decimal", "scale": 21}),
        ),
        (
            "a bound beyond a double's exact range",
            json!({"type": "integer", "max": 9007199254740992i64}),
        ),
        ("a fractional bound", json!({"type": "decimal", "max": 1.5})),
        (
            "a record field flag on a nested construct",
            json!({"type": "list", "items": {"type": "string", "optional": true}}),
        ),
    ];
    for (description, schema) in refused {
        assert!(
            check_schema(&schema).is_err(),
            "{description} must not pass the checker: {schema}"
        );
    }
}

#[test]
fn depth_is_capped_at_eight_and_the_exact_limit_passes() {
    // A list of lists ... of null: depth `levels` from the root.
    fn nested(levels: usize) -> Value {
        let mut schema = json!({"type": "null"});
        for _ in 1..levels {
            schema = json!({"type": "list", "items": schema});
        }
        schema
    }
    assert_eq!(check_schema(&nested(8)).unwrap(), Construct::List);
    assert_eq!(
        check_schema(&nested(9)),
        Err(SchemaError::TooDeep {
            path: "schema.items.items.items.items.items.items.items.items".to_string()
        })
    );
    // A record ladder reaches the same limit through `fields`.
    fn nested_records(levels: usize) -> Value {
        let mut schema = json!({"type": "null"});
        for _ in 1..levels {
            schema = json!({"type": "record", "fields": {"next": schema}});
        }
        schema
    }
    assert!(check_schema(&nested_records(8)).is_ok());
    assert!(matches!(
        check_schema(&nested_records(9)),
        Err(SchemaError::TooDeep { .. })
    ));
}

#[test]
fn a_reply_must_fit_its_record_exactly() {
    let schema = json!({"type": "record", "fields": {
        "running": {"type": "boolean", "nullable": true},
        "exitCode": {"type": "integer", "nullable": true, "min": -2147483648, "max": 2147483647},
        "stdout": {"type": "string", "maxBytes": 4},
        "tag": {"type": "string", "enum": ["a", "b"], "optional": true}
    }});
    assert_eq!(check_schema(&schema).unwrap(), Construct::Record);
    assert!(validate(
        &schema,
        &json!({"running": null, "exitCode": 0, "stdout": "ab\nc"})
    )
    .is_ok());
    // A key the record does not publish is refused, never forwarded.
    assert_eq!(
        validate(
            &schema,
            &json!({"running": true, "exitCode": 1, "stdout": "", "extra": 1})
        ),
        Err(SchemaError::UnknownField {
            path: "value".to_string(),
            name: "extra".to_string()
        })
    );
    // A required field the handler did not supply is missing, never defaulted.
    assert_eq!(
        validate(&schema, &json!({"running": true, "stdout": ""})),
        Err(SchemaError::MissingField {
            path: "value".to_string(),
            name: "exitCode".to_string()
        })
    );
    // An optional field may be absent but not null (it is not nullable).
    assert!(validate(
        &schema,
        &json!({"running": null, "exitCode": 0, "stdout": ""})
    )
    .is_ok());
    assert_eq!(
        validate(
            &schema,
            &json!({"running": null, "exitCode": 0, "stdout": "", "tag": null})
        ),
        Err(SchemaError::ValueMismatch {
            path: "value.tag".to_string(),
            expected: "string".to_string(),
            found: "null".to_string()
        })
    );
    // Byte limits count UTF-8 bytes, not characters.
    assert_eq!(
        validate(
            &schema,
            &json!({"running": null, "exitCode": 0, "stdout": "ééé"})
        ),
        Err(SchemaError::LimitExceeded {
            path: "value.stdout".to_string(),
            keyword: "maxBytes",
            limit: 4,
            found: 6
        })
    );
    // The integer bound is applied.
    assert_eq!(
        validate(
            &schema,
            &json!({"running": null, "exitCode": 2147483648i64, "stdout": ""})
        ),
        Err(SchemaError::ValueMismatch {
            path: "value.exitCode".to_string(),
            expected: "integer from -2147483648 to 2147483647".to_string(),
            found: "2147483648".to_string()
        })
    );
    // An enum member outside the list is refused.
    assert!(matches!(
        validate(
            &schema,
            &json!({"running": null, "exitCode": 0, "stdout": "", "tag": "c"})
        ),
        Err(SchemaError::ValueMismatch { .. })
    ));
}

#[test]
fn type_mismatches_name_the_path_and_the_expected_construct() {
    let schema = json!({"type": "record", "fields": {
        "items": {"type": "list", "items": {"type": "record", "fields": {
            "text": {"type": "string"}}}}
    }});
    assert_eq!(
        validate(&schema, &json!({"items": [{"text": "ok"}, {"text": 7}]})),
        Err(SchemaError::ValueMismatch {
            path: "value.items[1].text".to_string(),
            expected: "string".to_string(),
            found: "integer".to_string()
        })
    );
    assert_eq!(
        validate(&schema, &json!({"items": "not a list"})),
        Err(SchemaError::ValueMismatch {
            path: "value.items".to_string(),
            expected: "list".to_string(),
            found: "string".to_string()
        })
    );
}

#[test]
fn integers_beyond_a_doubles_exact_range_are_refused_even_unbounded() {
    let schema = json!({"type": "integer"});
    assert!(validate(&schema, &json!({"n": 0}).get("n").cloned().unwrap()).is_ok());
    assert_eq!(
        validate(&schema, &json!(9007199254740992i64)),
        Err(SchemaError::IntegerOutOfRange {
            path: "value".to_string(),
            value: "9007199254740992".to_string()
        })
    );
    assert!(validate(&schema, &json!(-9007199254740991i64)).is_ok());
    // A value the language calls a decimal is not an integer.
    assert!(matches!(
        validate(&schema, &json!(1.5)),
        Err(SchemaError::ValueMismatch { .. })
    ));
}

#[test]
fn decimals_respect_their_bounds_and_stated_scale() {
    let schema = json!({"type": "decimal", "min": 0, "max": 100, "scale": 2});
    assert!(validate(&schema, &json!(12.25)).is_ok());
    assert!(validate(&schema, &json!(100)).is_ok());
    assert!(matches!(
        validate(&schema, &json!(100.5)),
        Err(SchemaError::ValueMismatch { .. })
    ));
    assert!(matches!(
        validate(&schema, &json!(0.125)),
        Err(SchemaError::ValueMismatch { .. })
    ));
    assert!(matches!(
        validate(&schema, &json!(-1)),
        Err(SchemaError::ValueMismatch { .. })
    ));
}

/// `scale` counts decimal places in the value itself, not in one spelling
/// of it. A small value is written in exponent form (`1e-7`), which has no
/// decimal point at all, and it has seven fractional places anyway; a
/// whole value written with an exponent (`1e21`) has none.
#[test]
fn decimal_scale_counts_fractional_places_not_spelling_punctuation() {
    let two_places = json!({"type": "decimal", "scale": 2});

    // Around ECMAScript's switch to exponent form: 0.000001 and 1e-7 are
    // both past two places, one spelled with a decimal point and one with
    // an exponent, and both must be refused. A check that read the
    // exponent form as having no fraction would accept 1e-7 here.
    assert!(matches!(
        validate(&two_places, &json!(0.000001)),
        Err(SchemaError::ValueMismatch { .. })
    ));
    assert!(matches!(
        validate(&two_places, &json!(1e-7)),
        Err(SchemaError::ValueMismatch { .. })
    ));

    // Controls that pin each value's own place count: six places admits
    // 0.000001 and refuses 1e-7; seven admits both. A check that treated
    // the exponent form as zero places could not refuse 1e-7 at six.
    let six_places = json!({"type": "decimal", "scale": 6});
    assert!(validate(&six_places, &json!(0.000001)).is_ok());
    assert!(matches!(
        validate(&six_places, &json!(1e-7)),
        Err(SchemaError::ValueMismatch { .. })
    ));
    let seven_places = json!({"type": "decimal", "scale": 7});
    assert!(validate(&seven_places, &json!(1e-7)).is_ok());

    // Values that lose their exponent when written out: 1.5e-6 is
    // 0.0000015 (seven places) and 1.5e-2 is 0.015 (three).
    assert_eq!(canonical_number_text(1.5e-6).as_deref(), Some("0.0000015"));
    assert_eq!(canonical_number_text(1.5e-2).as_deref(), Some("0.015"));
    assert!(matches!(
        validate(&two_places, &json!(1.5e-6)),
        Err(SchemaError::ValueMismatch { .. })
    ));
    assert!(matches!(
        validate(&two_places, &json!(1.5e-2)),
        Err(SchemaError::ValueMismatch { .. })
    ));
    let three_places = json!({"type": "decimal", "scale": 3});
    assert!(validate(&three_places, &json!(1.5e-2)).is_ok());

    // A whole value has no fractional places however it is spelled,
    // including the exponent form 1e21 that ECMAScript uses for it.
    assert_eq!(canonical_number_text(1e21).as_deref(), Some("1e+21"));
    assert!(validate(&two_places, &json!(1e21)).is_ok());
    assert!(validate(&two_places, &json!(100)).is_ok());

    // The exact limit still passes, and one place past it is refused.
    assert!(validate(&two_places, &json!(0.01)).is_ok());
    assert!(matches!(
        validate(&two_places, &json!(0.001)),
        Err(SchemaError::ValueMismatch { .. })
    ));
}
