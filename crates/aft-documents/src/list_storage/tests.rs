use super::*;

#[test]
fn document_list_rejects_an_older_snapshot_at_rename() {
    let dir =
        private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-document-list").unwrap();
    let cache = dir.path().join("cache");
    let root = dir.path().join("root");
    let older = Publication::reserve(&cache, &root);
    let newer = Publication::reserve(&cache, &root);

    newer.publish(b"new checkpoint").unwrap();
    assert!(older.publish(b"old checkpoint").is_err());
    assert_eq!(
        load(&cache, &root).as_deref(),
        Some(b"new checkpoint".as_slice())
    );
}
