//! A checkout state written before path names were shared between lists,
//! kept as a file: this build must read it, and must write the same bytes
//! for the same records. States are shared by every AFT version that opens
//! a store, so their bytes may only change together with their format.

use super::*;

const GOLDEN: &[u8] = include_bytes!("../../tests/fixtures/checkout_state/state-v3.bin");

fn stat(size: u64, mtime_ns: i64) -> StatEvidence {
    StatEvidence {
        size,
        mtime_ns,
        ctime_ns: mtime_ns + 3,
        birth_ns: Some(mtime_ns - 1_000),
        file_id: 9_000 + size,
        device: 16_777_231,
        usn: None,
        journal: None,
        observed_ns: mtime_ns + 5_000_000_000,
    }
}

fn record(path: &[u8], kind: PathKind, language: &str, stat: StatEvidence) -> PathRecord {
    PathRecord {
        path: path.into(),
        mode: 0o100_644,
        kind,
        content: ContentKey::of(path),
        link: Default::default(),
        stat: stat.into(),
        language: language.into(),
    }
}

/// One record of every kind, each optional stat field present and absent,
/// the extremes of the numbers, names that are not UTF-8, and names that
/// are the start of the next one.
fn state() -> CheckoutState {
    let now = 1_766_448_000_000_000_000;
    let mut link = record(b"docs/latest", PathKind::Symlink, "", stat(6, now));
    link.mode = 0o120_000;
    link.link = b"v2/\xffguide"[..].to_vec().into();
    let mut windows = stat(40, now + 7);
    windows.usn = Some(0);
    windows.journal = Some(u64::MAX);
    windows.birth_ns = None;
    let extreme = StatEvidence {
        size: u64::MAX,
        mtime_ns: i64::MIN,
        ctime_ns: i64::MAX,
        birth_ns: Some(i64::MIN),
        file_id: u64::MAX,
        device: u64::MAX,
        usn: Some(u64::MAX),
        journal: Some(0),
        observed_ns: i64::MIN,
    };
    let mut script = record(b"bin/run", PathKind::Text, "bash", stat(12, now));
    script.mode = 0o100_755;
    let records = vec![
        record(b"src/lib.rs", PathKind::Text, "rust", stat(100, now)),
        record(b"src/lib.rs.orig", PathKind::Text, "", stat(101, now - 1)),
        record(b"src/lib", PathKind::Binary, "", stat(5_000_000, now)),
        record(b"src/na\xefve.rs", PathKind::Text, "rust", stat(33, now)),
        record(b"\xff\xfe/raw", PathKind::Unreadable, "", stat(0, 0)),
        record(b"web/app.ts", PathKind::Text, "typescript", windows),
        record(
            b"web/bundle.js",
            PathKind::Large,
            "javascript",
            stat(2_000_000, now),
        ),
        record(b"web/video.mp4", PathKind::Oversize, "", extreme),
        record(b"web/zero", PathKind::Text, "", StatEvidence::default()),
        record(
            "web/\u{e9}t\u{e9}.py".as_bytes(),
            PathKind::Text,
            "python",
            stat(8, now),
        ),
        script,
        link,
    ];
    let count = records.len();
    let fragments = (0..count)
        .map(|index| (index % 3 == 1).then(|| Digest128::of(&[index as u8])))
        .collect();
    CheckoutState::new(
        b"tree and index".to_vec(),
        Digest128::of(b"attributes"),
        records,
    )
    .unwrap()
    .with_root(Path::new("/work/repo"))
    .with_fragments_for(fragments, "extractor 1")
    .unwrap()
    .with_skipped_directories(
        [(
            b"lock\xffed".to_vec(),
            "permission denied (os error 13)".to_string(),
        )]
        .into(),
    )
    .with_skipped_parses([(b"src/lib.rs".to_vec(), "no grammar".to_string())].into())
    .unwrap()
}

#[test]
fn a_state_keeps_the_bytes_an_older_build_wrote() {
    if let Some(path) = std::env::var_os("AFT_WRITE_GOLDEN_STATE") {
        std::fs::write(path, state().encode()).unwrap();
        return;
    }
    let read = CheckoutState::decode(GOLDEN).unwrap();
    assert_eq!(read, state());
    assert!(
        read.encode() == GOLDEN,
        "a state read and written again differs"
    );
    assert!(state().encode() == GOLDEN, "a state built here differs");
}
