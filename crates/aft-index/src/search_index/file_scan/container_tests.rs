use super::*;

thread_local! {
    static BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn record_bytes(count: usize) {
    BYTES.with(|bytes| bytes.set(bytes.get() + count));
}

#[test]
fn ordinary_grep_checks_container_magic_without_reading_the_body() {
    let dir = tempfile::tempdir().unwrap();
    for (suffix, magic) in [
        ("pdf", b"%PDF-1.6\n".as_slice()),
        ("docx", b"PK\x03\x04".as_slice()),
        ("xlsx", b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1".as_slice()),
        ("epub", b"PK\x03\x04".as_slice()),
    ] {
        let path = dir.path().join(format!("example.{suffix}"));
        let mut bytes = vec![b'x'; 8192];
        bytes[..magic.len()].copy_from_slice(magic);
        std::fs::write(&path, &bytes).unwrap();

        let probe = || {
            open_grep_file(
                &path,
                None,
                false,
                crate::large_read::Site::GrepFallback,
                || false,
            )
        };
        BYTES.set(0);
        assert!(
            probe().as_ref().is_err_and(is_binary_grep_input),
            "{suffix}"
        );
        assert_eq!(BYTES.get(), aft_documents::HEAD_BYTES, "{suffix}");

        bytes.fill(b'x');
        std::fs::write(&path, &bytes).unwrap();
        BYTES.set(0);
        let Ok(GrepFileRead::Whole(text)) = probe() else {
            panic!("a text file named .{suffix} must remain searchable");
        };
        assert_eq!(text, bytes);
        assert_eq!(BYTES.get(), bytes.len(), "{suffix}");
    }
}
