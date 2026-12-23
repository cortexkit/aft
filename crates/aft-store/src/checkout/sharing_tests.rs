//! What a state's records hold in memory, and that states share their names.

use super::*;
use crate::heap::heap_bytes_of;
use crate::names::has_after_sweep;

fn record(path: &[u8], content: &str) -> PathRecord {
    PathRecord {
        path: path.into(),
        mode: 0o100_644,
        kind: PathKind::Text,
        content: ContentKey::of(content.as_bytes()),
        link: LinkTarget::default(),
        stat: StatEvidence {
            birth_ns: Some(5),
            ..StatEvidence::default()
        }
        .into(),
        language: "rust".into(),
    }
}

fn state(paths: impl IntoIterator<Item = Vec<u8>>) -> CheckoutState {
    let records = paths
        .into_iter()
        .map(|path| record(&path, "text"))
        .collect();
    CheckoutState::new(Vec::new(), Digest128::of(b""), records).unwrap()
}

fn reread(state: &CheckoutState) -> CheckoutState {
    CheckoutState::decode(&state.encode()).unwrap()
}

/// Whether the two states hold the very same allocation for every path.
fn share_every_name(a: &CheckoutState, b: &CheckoutState) -> bool {
    a.path_count() == b.path_count()
        && a.paths
            .iter()
            .zip(b.paths.iter())
            .all(|(a, b)| a.path.shares_with(&b.path))
}

#[test]
fn a_path_of_a_state_takes_at_most_148_bytes() {
    const FILES: usize = 10_000;
    let names = |index| format!("crates/module/src/folder/file_{index:05}.rs").into_bytes();
    let built = state((0..FILES).map(names));
    let read = reread(&built)
        .with_fragments(vec![Some(Digest128::of(b"fragment")); FILES])
        .unwrap();
    // The records a scan gathers sit in a list with room to grow.
    let mut grown = Vec::with_capacity(2 * FILES);
    grown.extend((0..FILES).map(|index| record(&names(index), "text")));
    let grown = CheckoutState::new(Vec::new(), Digest128::of(b""), grown).unwrap();
    for (state, per_file) in [(&read, 148), (&built, 130), (&grown, 130)] {
        let bytes = heap_bytes_of(state);
        assert!(
            bytes <= per_file * FILES,
            "{} bytes per file",
            bytes / FILES
        );
    }
}

#[test]
fn states_read_apart_share_their_names() {
    let paths = || [&b"src/a.rs"[..], b"src/b.rs", b"src/\xffc.rs"].map(<[u8]>::to_vec);
    let first = state(paths());
    let second = reread(&first);
    let third = reread(&first);
    assert!(share_every_name(&first, &second));
    assert!(share_every_name(&second, &third));
    assert_eq!(second, first);
}

#[test]
fn edits_deletions_and_renames_leave_the_shared_base_alone() {
    let base = state(
        [
            &b"a.rs"[..],
            b"dir/b.rs",
            b"dir/c.rs",
            b"dir/\xfe.rs",
            b"z.rs",
        ]
        .map(<[u8]>::to_vec),
    );
    let other = base.clone();
    let mut edited = base.clone();
    let name = |path: &[u8]| base.get(path).unwrap().path.clone();
    let changes = [
        (name(b"a.rs"), Some(record(b"a.rs", "changed"))),
        (name(b"dir/b.rs"), None),
        // Renamed.
        (name(b"dir/\xfe.rs"), None),
        (b"dir/\xfd.rs".into(), Some(record(b"dir/\xfd.rs", "text"))),
        (b"dir0".into(), Some(record(b"dir0", "text"))),
    ];
    edited.apply_scan_changes(changes.into()).unwrap();
    let flat = CheckoutState::new(
        Vec::new(),
        Digest128::of(b""),
        vec![
            record(b"a.rs", "changed"),
            record(b"dir/c.rs", "text"),
            record(b"dir/\xfd.rs", "text"),
            record(b"dir0", "text"),
            record(b"z.rs", "text"),
        ],
    )
    .unwrap();
    assert_eq!(edited, flat);
    assert_eq!(edited.encode(), flat.encode());
    assert!(share_every_name(&edited, &flat));
    assert!(share_every_name(&edited, &reread(&edited)));
    let inside = |state: &CheckoutState| {
        state
            .directory_records(b"dir")
            .map(|record| record.path.to_vec())
            .collect::<Vec<_>>()
    };
    assert_eq!(inside(&edited), [&b"dir/c.rs"[..], b"dir/\xfd.rs"]);
    assert_eq!(edited.paths()[edited.directory(b"dir")].len(), 2);
    assert!(edited.get(b"dir/b.rs").is_none());
    assert_eq!(edited.position(b"z.rs"), Some(4));

    // The state the edits were made on, and its other copy, are as before.
    assert_eq!(other, base);
    assert!(Arc::ptr_eq(&base.paths.base, &edited.paths.base));
    assert_eq!(
        inside(&other),
        [&b"dir/b.rs"[..], b"dir/c.rs", b"dir/\xfe.rs"]
    );
    // An edit undone leaves nothing over the base.
    edited
        .apply_scan_changes(
            [
                (name(b"a.rs"), Some(record(b"a.rs", "text"))),
                (name(b"dir/b.rs"), Some(record(b"dir/b.rs", "text"))),
                (name(b"dir/\xfe.rs"), Some(record(b"dir/\xfe.rs", "text"))),
                (b"dir/\xfd.rs".into(), None),
                (b"dir0".into(), None),
            ]
            .into(),
        )
        .unwrap();
    assert!(edited.paths.edits.is_empty());
    assert_eq!(edited, base);
}

#[test]
fn a_name_leaves_the_process_after_the_last_state_with_it() {
    let path = b"only the states of this test/hold.rs";
    let first = state([path.to_vec()]);
    let second = reread(&first);
    drop(first);
    assert!(has_after_sweep(path));
    drop(second);
    assert!(!has_after_sweep(path));
}
