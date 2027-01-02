use super::*;

#[test]
fn broad_grep_preserves_matches_at_the_io_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::policy_path::policy_path(dir.path());
    let file = root.join("plain.txt");
    std::fs::write(&file, "needle in the first file\n").unwrap();
    let ctx = crate::test_context(
        crate::context::default_language_provider_factory(),
        crate::config::Config {
            project_root: Some(root),
            ..Default::default()
        },
    );
    AFTER_SEARCH.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let deadline = crate::bounded_io::current().unwrap().deadline;
            let err = crate::bounded_io::check_request_deadline(&file, deadline).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        }));
    });
    let request = serde_json::from_value(
        serde_json::json!({"id":"deadline", "command":"grep", "pattern":"needle"}),
    )
    .unwrap();
    let reply = handle_grep(&request, &ctx);
    assert!(reply.success, "{:?}", reply.data);
    assert_eq!(reply.data["total_matches"], 1);
    assert_eq!(reply.data["complete"], false);
    assert!(reply.data["text"]
        .as_str()
        .unwrap()
        .contains("checked 1 file"));
    assert!(reply.data["text"]
        .as_str()
        .unwrap()
        .contains("narrow with path or include"));
}
