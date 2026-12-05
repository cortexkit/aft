use super::*;

#[test]
fn edit_hunks_include_three_numbered_context_lines_on_each_side() {
    let mut hunks = Hunks::default();
    diff(
        &mut hunks,
        "0\n1\n2\n3\nold\n5\n6\n7\n8\n",
        "0\n1\n2\n3\nnew\nadded\n5\n6\n7\n8\n",
    );
    assert!(!hunks.truncated);
    assert_eq!(
        hunks.items,
        [
            json!({"title":"Change 1 · lines 5–6","oldStart":2,"newStart":2,"lines":[
                {"kind":"context","text":"1"}, {"kind":"context","text":"2"}, {"kind":"context","text":"3"},
                {"kind":"delete","text":"old"}, {"kind":"add","text":"new"}, {"kind":"add","text":"added"},
                {"kind":"context","text":"5"}, {"kind":"context","text":"6"}, {"kind":"context","text":"7"}
            ]})
        ]
    );
}

#[test]
fn edit_hunks_keep_a_visible_prefix_within_the_escaped_byte_budget() {
    let mut hunks = Hunks::default();
    let after = "\"é".repeat(1_000) + "\n";
    diff(&mut hunks, "old\n", &after.repeat(100));
    assert!(hunks.truncated);
    let mut detail = json!({"schema":"aft/files-detail/1"});
    hunks.attach(&mut detail);
    let limit = crate::edit::DIFF_RESPONSE_BUDGET;
    let detail = super::super::records::cut_detail(detail, limit).unwrap();
    assert!(bytes(&detail) <= limit);
    assert_eq!(detail["truncated"], true);
    let lines = detail["hunks"][0]["lines"].as_array().unwrap();
    assert_eq!(lines[0], json!({"kind":"delete","text":"old"}));
    assert_eq!(lines[1]["text"], after.trim_end());
    assert!(lines.len() < 101);
}
