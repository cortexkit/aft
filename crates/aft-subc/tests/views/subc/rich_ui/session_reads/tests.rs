use super::*;

#[test]
fn pipeline_review_session_read_preflight_reuses_only_the_same_file_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("range.txt");
    let mut contents = b"app range-read fixture\n".repeat(8 * 1024);
    std::fs::write(&path, &contents).unwrap();
    SCANNED_BYTES.set(Some(0));
    assert_eq!(file_kind(&path).unwrap(), None);
    assert_eq!(SCANNED_BYTES.replace(Some(0)), Some(contents.len()));
    assert_eq!(file_kind(&path).unwrap(), None);
    assert_eq!(SCANNED_BYTES.replace(None), Some(0));

    let replacement = dir.path().join("replacement.txt");
    *contents.last_mut().unwrap() = 0xff;
    std::fs::write(&replacement, &contents).unwrap();
    let modified =
        filetime::FileTime::from_last_modification_time(&std::fs::metadata(&path).unwrap());
    filetime::set_file_mtime(&replacement, modified).unwrap();
    std::fs::rename(replacement, &path).unwrap();
    assert_eq!(file_kind(&path).unwrap(), Some("binary"));
}
