use super::{
    tests::{database, page, scope},
    *,
};
use aft_base::protocol::HARNESS_DISPLAY_META_KEY as DISPLAY;

#[test]
fn harness_display_yields_page_space_without_reducing_the_result() {
    let conn = database();
    let scope = scope("owner");
    let key = Key {
        carrier: "carrier".into(),
        call_key: "call".into(),
    };
    let result = json!({
        "isError": false,
        "content": [{"type": "text", "text": "Retained text"}],
        "structuredContent": {"counter": 3},
        "_meta": {"unrelated": true},
    });
    let settle_with = |conn: &Connection, result: &Value| {
        let frame = RecordedFrame {
            ty: FrameType::Response,
            body: serde_json::to_vec(result).unwrap(),
        };
        admit(conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
        settle(conn, &key, &frame, "ok", None, 100).unwrap();
    };
    let baseline = database();
    settle_with(&baseline, &result);
    let mut with_display = result;
    with_display["_meta"][DISPLAY] = json!({"details": {"text": "drawing".repeat(500)}});
    settle_with(&conn, &with_display);
    let max_body = 1024;
    let compact = page(&conn, "carrier", None, None, 100, max_body);
    let mut expected = page(&baseline, "carrier", None, None, 100, max_body);
    // Event ids are minted separately for the two otherwise identical calls.
    expected["entries"][0]["event_id"] = compact["entries"][0]["event_id"].clone();
    assert_eq!(
        serde_json::to_vec(&compact).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
    assert_eq!(compact["entries"][0]["reduced"], false);
    assert_eq!(
        page(&conn, "carrier", None, None, 100, usize::MAX)["entries"][0]["result"],
        with_display
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&get(&conn, &key).unwrap().unwrap().frame.unwrap().body)
            .unwrap(),
        with_display
    );

    let body = |conn: &Connection, max_body| match withdraw(conn, &key, Some(&scope), 100, max_body)
        .unwrap()
    {
        Withdrawal::Answer { body, .. } => body,
        _ => panic!("expected a completed answer"),
    };
    assert_eq!(body(&conn, max_body), body(&baseline, max_body));
    let frozen_full = database();
    settle_with(&frozen_full, &with_display);
    let original = body(&frozen_full, usize::MAX);
    assert_eq!(body(&frozen_full, max_body), body(&baseline, max_body));
    assert_eq!(body(&frozen_full, usize::MAX), original);
}
