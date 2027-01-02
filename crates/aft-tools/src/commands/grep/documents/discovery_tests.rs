use super::*;

#[test]
fn document_grep_discloses_a_cutoff_before_the_first_document() {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::policy_path::policy_path(dir.path());
    let storage = tempfile::tempdir().unwrap();
    std::fs::write(
        root.join("undiscovered.eml"),
        b"Subject: A note\n\nneedle\n",
    )
    .unwrap();
    let ctx = crate::test_context(
        crate::context::default_language_provider_factory(),
        crate::config::Config {
            project_root: Some(root),
            storage_dir: Some(storage.path().to_path_buf()),
            ..Default::default()
        },
    );
    let req =
        serde_json::from_value(json!({"id":"walk-limit", "command":"grep", "pattern":"needle"}))
            .unwrap();

    let reply =
        aft_index::grep_executor::with_walk_limit(0, || super::super::handle_grep(&req, &ctx));
    assert!(reply.success, "{:?}", reply.data);
    assert_eq!(reply.data["complete"], false);
    // The walk's own sentence covers documents too; a second one would only repeat it.
    assert_eq!(reply.data["walk_truncated"], true);
    let text = reply.data["text"].as_str().unwrap();
    assert!(text.contains("were not searched"), "{text}");
    assert!(!text.contains("Document discovery"), "{text}");
}
