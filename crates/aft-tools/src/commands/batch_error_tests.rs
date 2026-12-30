use super::*;
use crate::{config::Config, language::StubProvider};
use serde_json::json;

fn run(source: &str, edits: Value) -> Response {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("example.txt");
    std::fs::write(&path, source).unwrap();
    let request = serde_json::from_value(json!({
        "id": "test", "command": "batch", "file": path,
        "edits": edits, "preview": true
    }))
    .unwrap();
    let context = crate::test_context(Box::new(StubProvider), Config::default());
    handle_batch(&request, &context)
}

#[test]
fn batch_overlap_identifies_call_order_and_affected_lines() {
    let response = run(
        "one\ntwo\nthree\nfour\n",
        json!([
            {"oldString": "two\nthree", "newString": "x"},
            {"oldString": "one", "newString": "z"},
            {"line_start": 1, "line_end": 2, "content": "y"}
        ]),
    );
    assert_eq!(response.data["code"], "overlapping_edits");
    assert_eq!(response.data["message"], "edits[0] (lines 2-3) and edits[2] (lines 1-2) overlap. Combine them into one edit; every edit is matched against the file as it was before the call.");
}

#[test]
fn batch_replace_all_reports_the_colliding_occurrence() {
    let response = run(
        "one\ntwo\nthree\none\ntwo\n",
        json!([
            {"oldString": "one\ntwo", "newString": "x", "replaceAll": true},
            {"oldString": "three\none", "newString": "y"}
        ]),
    );
    assert_eq!(response.data["code"], "overlapping_edits");
    assert!(response.data["message"]
        .as_str()
        .unwrap()
        .starts_with("edits[0] (lines 4-5) and edits[1] (lines 3-4) overlap."));
}

#[test]
fn batch_replace_all_can_overlap_itself_when_fuzzy() {
    let response = run(
        " A\n A\n A\n",
        json!([
            {"oldString": "A\nA", "newString": "x", "replaceAll": true}
        ]),
    );
    assert_eq!(response.data["code"], "overlapping_edits");
    let message = response.data["message"].as_str().unwrap();
    assert!(message.contains("edits[0] (lines 1-2)"), "{message}");
    assert!(message.contains("edits[0] (lines 2-3)"), "{message}");
}

#[test]
fn batch_miss_only_mentions_earlier_new_text_containing_the_exact_needle() {
    let earlier = json!({"oldString": "alpha", "newString": "created phrase"});
    let missing = json!({"oldString": "created phrase", "newString": "done"});
    let response = run("alpha\n", json!([earlier, missing]));
    assert_eq!(response.data["code"], "batch_edit_failed");
    assert!(response.data["message"]
        .as_str()
        .unwrap()
        .ends_with("It appears in the new text of edits[0]: put both changes into one edit."));
    for edits in [
        json!([{"oldString": "missing", "newString": "x"}, {"oldString": "alpha", "newString": "missing"}]),
        json!([{"oldString": "alpha", "newString": "MISSING"}, {"oldString": "missing", "newString": "x"}]),
        json!([{"line_start": 1, "line_end": 1, "content": "other", "newString": "missing"}, {"oldString": "missing", "newString": "x"}]),
    ] {
        let response = run("alpha\n", edits);
        assert_eq!(response.data["code"], "batch_edit_failed");
        assert!(!response.data["message"]
            .as_str()
            .unwrap()
            .contains("It appears in the new text"));
    }
    let response = run(
        "alpha\ncreated phrase\n",
        json!([
            {"oldString": "alpha", "newString": "created phrase"},
            {"oldString": "created phrase", "newString": "done"}
        ]),
    );
    assert!(response.success, "{:?}", response.data);
}
