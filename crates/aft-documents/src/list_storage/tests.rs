use super::*;

#[test]
fn document_list_rejects_an_older_snapshot_at_rename() {
    let dir =
        private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-document-list").unwrap();
    let cache = dir.path().join("cache");
    let root = dir.path().join("root");
    let older = Publication::reserve(&cache, &root);
    let newer = Publication::reserve(&cache, &root);

    let write = |bytes: &'static [u8]| {
        move |out: &mut Vec<u8>| {
            out.extend_from_slice(bytes);
            Ok(())
        }
    };
    newer.publish(write(b"new checkpoint")).unwrap();
    assert!(older.publish(write(b"old checkpoint")).is_err());
    assert_eq!(
        load(&cache, &root).map(|saved| saved.bytes),
        Some(b"new checkpoint".to_vec())
    );
}
