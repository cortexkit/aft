use super::*;
use cortexkit_role_tool_display::{
    schema::{validate_completion, validate_detail, validate_record},
    validate_write, DisplayKind, DisplayWrite,
};

#[test]
fn every_design_example_has_exact_jcs_bytes_and_validates() {
    let examples: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../../aft/tests/fixtures/tool_views/display-examples.json"
    ))
    .unwrap();
    assert_eq!(examples.len(), 32);
    let pin = crate::subc::tool_views::SHIPPED.keys().next().unwrap();
    for example in examples {
        let schema = if example["schema"] == "bash" {
            bash_schema()
        } else {
            files_schema()
        };
        let body = example["body"].as_object().unwrap();
        let kind = match example["kind"].as_str().unwrap() {
            "record" => {
                validate_record(body, &schema).unwrap();
                DisplayKind::Record
            }
            "completion" => {
                validate_completion(body, &schema).unwrap();
                DisplayKind::Completion
            }
            "detail" => {
                validate_detail(body).unwrap();
                DisplayKind::Detail
            }
            _ => unreachable!(),
        };
        let expected = example["jcs"].as_str().unwrap().as_bytes();
        assert_eq!(canonical_body(body).unwrap(), expected);
        let write = DisplayWrite::new(
            subc_protocol::Principal::Direct,
            "example",
            kind,
            pin,
            body.clone(),
        );
        assert_eq!(
            validate_write(&write, &super::super::outbox::ceilings()).unwrap(),
            expected
        );
    }
}

#[test]
fn extension_fields_are_typed_and_standard_fields_are_never_redeclared() {
    for schema in [bash_schema(), files_schema()] {
        schema.validate().unwrap();
    }
    assert_eq!(bash_schema().fields["target"], FieldKind::Code);
    assert_eq!(bash_schema().fields["taskId"], FieldKind::Id);
    assert!(cortexkit_role_tool_display::schema::validate_record(
        &object(json!({"durationMs":0,"outcome":"success","target":"raw,8c"})),
        &bash_schema()
    )
    .is_err());
}

#[test]
fn detail_byte_limit_is_canonical_and_marks_every_cut() {
    let body = json!({"schema":"aft/bash-detail/1","revision":1,"phase":"foreground_finished","stdout":"\"é\n".repeat(300),"stderr":""});
    let exact = size(&body);
    assert_eq!(cut_detail(body.clone(), exact), Some(body.clone()));
    let cut = cut_detail(body.clone(), exact - 1).unwrap();
    assert!(size(&cut) <= exact - 1);
    assert_eq!(cut["truncated"], true);
    assert_eq!(cut["omittedItems"], 0);
    let omitted = body["stdout"].as_str().unwrap().len() - cut["stdout"].as_str().unwrap().len();
    assert_eq!(cut["omittedBytes"], omitted);
    assert!(cut_detail(body, 2).is_none());
}

#[test]
fn files_cut_drops_content_before_entries_and_budgets_cut_metadata() {
    let body = json!({"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":"src/huge.rs","diff":"x".repeat(4_000_000)}]});
    let cut = cut_detail(body, 3_145_728).unwrap();
    assert_eq!(
        cut,
        json!({"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":"src/huge.rs","diffOmitted":true}],"truncated":true,"omittedItems":0,"omittedBytes":4_000_000})
    );
    let smaller = cut_detail(json!({"schema":"aft/files-detail/1","revision":1,"files":[{"change":"modified","path":"long-name".repeat(200),"diff":"abcd"}]}), 150).unwrap();
    assert_eq!(smaller["omittedItems"], 1);
    assert_eq!(smaller["omittedBytes"], 4);
    assert!(size(&smaller) <= 150);
}

#[test]
fn files_cut_keeps_the_total_when_patch_failure_details_are_omitted() {
    let body = json!({
        "schema":"aft/files-detail/1", "revision":1, "files":[],
        "patchFailureCount":2,
        "patchFailures":[{"path":"one.txt","kind":"expected_lines"},
            {"path":"two.txt","hunks":[{"lines":[{"text":"x".repeat(1000)}]}]}],
    });
    let cut = cut_detail(body, 300).unwrap();
    assert_eq!(cut["patchFailureCount"], 2);
    assert_eq!(
        cut["patchFailures"],
        json!([{"path":"one.txt","kind":"expected_lines"}])
    );
    assert_eq!(cut["truncated"], true);
    assert_eq!(cut["omittedItems"], 1);
    assert_eq!(cut["omittedBytes"], 1007);
}
