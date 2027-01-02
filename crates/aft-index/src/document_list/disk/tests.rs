use super::*;
use crate::document_list::{trigrams, Entry};
use aft_base::native_stat::FileIdentity;
use aft_documents::{passages::Totals, Conversion, DocumentError, Format, UnsupportedProbe};
use aft_store::Digest128;
use std::sync::atomic::Ordering::Relaxed;

fn stamp(identity: FileIdentity) -> NativeStat {
    NativeStat {
        identity,
        size: 0x1234_5678_4321,
        modified_ns: 0x1234_5678_8765_4321,
        changed_ns: -0x1111_3333_4444_5555,
        mode: 0x1234_5678,
        reuse_supported: true,
    }
}

fn unix_stamp() -> NativeStat {
    stamp(FileIdentity::Unix {
        dev: 0xfedcba,
        ino: 0x123456,
        birth: None,
    })
}

fn entry(stamp: NativeStat, failure: Option<DocumentError>) -> Entry {
    Entry {
        stamp,
        observed_ns: 0x1234_5678_9abc_def0_fedc_ba98_7654_3210,
        identity: DocumentIdentity::Document {
            format: Format::Word,
            version: Format::Word.version(),
            content: Some(*Digest128::of(b"document").as_bytes()),
            failure,
            trigrams: Some(aft_documents::trigrams::of_fields(["Užrašas with résumé"])),
            leaves_out_words: false,
            passage_totals: Some(Totals {
                passages: 123,
                words: 3456,
            }),
        },
    }
}

fn payload(list: &DocumentList) -> Vec<u8> {
    let mut bytes = Vec::new();
    encode(list, &mut bytes).unwrap();
    bytes
}

#[test]
fn document_list_format_four_round_trips_every_field() {
    let failures = [
        None,
        Some(DocumentError::Protected),
        Some(DocumentError::Damaged {
            what: "prøblem".into(),
        }),
        Some(DocumentError::FileTooLarge {
            limit: 0x1_1010_0101,
        }),
        Some(DocumentError::UnpacksTooLarge { limit: u64::MAX }),
        Some(DocumentError::ReaderEnded {
            what: "early exit".into(),
        }),
        Some(DocumentError::ReaderEnded {
            what: String::new(),
        }),
        Some(DocumentError::NotSupported),
        Some(DocumentError::NeedsConversion {
            format: Conversion::Keynote,
        }),
    ];
    let stamps = [
        unix_stamp(),
        stamp(FileIdentity::Windows {
            volume: 0x7777_1234,
            id: [0x7f; 16],
            creation: -9,
        }),
        stamp(FileIdentity::StrictOnly {
            volume: u64::MAX,
            index: 0xfedc_ba98,
            birth: Some(u128::MAX),
        }),
        stamp(FileIdentity::Unix {
            dev: 0,
            ino: 0,
            birth: Some(0),
        }),
        stamp(FileIdentity::StrictOnly {
            volume: 5,
            index: 3,
            birth: None,
        }),
    ];
    let mut list = DocumentList::default();
    for (index, failure) in failures.into_iter().enumerate() {
        list.entries.insert(
            format!("path/{index}.docx").into(),
            entry(stamps[index % stamps.len()].clone(), failure),
        );
    }
    list.entries.insert(
        "refused.rtf".into(),
        Entry {
            stamp: NativeStat {
                reuse_supported: false,
                ..unix_stamp()
            },
            observed_ns: 9,
            identity: DocumentIdentity::refuse(
                Format::Unsupported(UnsupportedProbe::RichText),
                DocumentError::NotSupported,
            ),
        },
    );
    list.entries.insert(
        "same-suffix.docx".into(),
        Entry {
            stamp: unix_stamp(),
            observed_ns: 5,
            identity: DocumentIdentity::NotDocument,
        },
    );
    if let DocumentIdentity::Document {
        leaves_out_words, ..
    } = &mut list
        .entries
        .get_mut(Path::new("path/0.docx"))
        .unwrap()
        .identity
    {
        *leaves_out_words = true;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    list.publish(dir.path(), &root).unwrap();
    let restored = load(dir.path(), &root).unwrap();
    assert_eq!(
        serde_json::to_vec(&restored).unwrap(),
        serde_json::to_vec(&list).unwrap()
    );
}

#[test]
fn document_list_format_four_searches_odd_paths_without_decoding_rejected_entries() {
    let paths = [
        "same.docx",
        "same.docx.more.docx",
        "same/é.docx",
        "same/é-/β.docx",
        r"other\two\葉.docx",
    ];
    let mut list = DocumentList::default();
    for path in paths {
        list.entries.insert(path.into(), entry(unix_stamp(), None));
    }
    let snapshot = DocumentSnapshot(Binary::parse(payload(&list), paths.len()));
    let no_match = trigrams::for_folded("unrelated");
    let present = trigrams::for_folded("resume");
    for path in paths {
        let saved = snapshot.entry(Path::new(path)).unwrap();
        assert!(saved.matches(&unix_stamp()));
        let filter = saved.complete_filter().unwrap();
        assert!(!filter.may_match(&no_match));
        assert!(filter.may_match(&present));
    }
    #[cfg(windows)]
    assert!(snapshot.entry(Path::new("other/two/葉.docx")).is_some());
    assert!(snapshot.entry(Path::new("same/é-.docx")).is_none());
    let list = snapshot.0.as_ref().unwrap();
    assert_eq!(list.decoded.load(Relaxed), 0);
    assert!(snapshot
        .known(Path::new("same.docx"), &unix_stamp())
        .is_some());
    assert_eq!(list.decoded.load(Relaxed), 1);
}

#[test]
fn document_list_format_four_rejects_bad_counts_offsets_order_and_cuts() {
    let mut list = DocumentList::default();
    for path in ["a.docx", "b.docx"] {
        list.entries.insert(
            path.into(),
            entry(
                unix_stamp(),
                Some(DocumentError::Damaged { what: path.into() }),
            ),
        );
    }
    let valid = payload(&list);
    assert!(Binary::parse(valid.clone(), 2).is_some());
    assert!(Binary::parse(valid.clone(), 1).is_none());
    for cut in 0..valid.len() {
        assert!(
            Binary::parse(valid[..cut].to_vec(), 2).is_none(),
            "cut {cut}"
        );
    }
    for (at, value) in [
        (0, u32::MAX),
        (4, u32::MAX),
        (8, u32::MAX),
        (12, u32::MAX),
        (8 + 660, 0),
        (8 + 660 + 8, 0),
        (8 + 660 + 12, u32::MAX),
    ] {
        let mut bad = valid.clone();
        bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
        assert!(Binary::parse(bad, 2).is_none(), "field at {at}");
    }
    let mut descending = valid.clone();
    descending[8 + 2 * 660] = b'z';
    assert!(Binary::parse(descending, 2).is_none());

    // Mutations that leave the framing valid can change data fields; this loop
    // checks that neither validation nor a lookup on accepted bytes can panic.
    let mut state = 0x393e_2a9au64;
    for _ in 0..512 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let mut mutated = valid.clone();
        let index = (state >> 32) as usize % mutated.len();
        mutated[index] ^= 1 << (state & 7);
        if let Some(binary) = Binary::parse(mutated, 2) {
            for record in binary.records() {
                let path = record.path().unwrap();
                assert!(binary.entry(path).is_some());
                let _ = record.owned();
            }
        }
    }
}

#[test]
fn document_list_format_three_and_four_can_replace_each_others_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path();
    let root = cache.join("project");
    let saved = cache
        .join("documents/lists")
        .join(Digest128::of(root.as_os_str().as_encoded_bytes()).to_string());
    let mut list = DocumentList::default();
    list.entries
        .insert("first.docx".into(), entry(unix_stamp(), None));
    list.publish(cache, &root).unwrap();

    // The format-3 loader checks its magic before interpreting the root or records.
    let old_writer = |list: &DocumentList| {
        assert!(!std::fs::read(&saved)
            .unwrap()
            .starts_with(b"AFT Document List 3\n"));
        let payload = serde_json::to_vec(list).unwrap();
        let mut bytes = b"AFT Document List 3\n".to_vec();
        serde_json::to_writer(&mut bytes, &root).unwrap();
        bytes.push(b'\n');
        bytes.extend_from_slice(Digest128::of(&payload).as_bytes());
        bytes.extend_from_slice(&payload);
        std::fs::write(&saved, bytes).unwrap();
    };
    for path in ["first.docx", "second.docx"] {
        list.entries.clear();
        list.entries.insert(path.into(), entry(unix_stamp(), None));
        old_writer(&list);
        assert!(
            list_storage::load(cache, &root).is_some_and(|saved| saved.version == Version::Json)
        );
        let query = DocumentSnapshot::load(cache, &root);
        assert!(query.known(Path::new(path), &unix_stamp()).is_some());
        assert!(
            list_storage::load(cache, &root).is_some_and(|saved| saved.version == Version::Binary)
        );
        assert_eq!(
            serde_json::to_vec(&load(cache, &root).unwrap()).unwrap(),
            serde_json::to_vec(&list).unwrap()
        );
    }
    assert!(DocumentSnapshot::load(cache, &root)
        .entry(Path::new("first.docx"))
        .is_none());
}

#[test]
fn document_list_format_four_merges_changes_without_decoding_other_entries() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path();
    let root = cache.join("project");
    let mut list = DocumentList::default();
    for path in ["a.docx", "c.docx", "d.docx"] {
        list.entries.insert(
            path.into(),
            entry(
                unix_stamp(),
                Some(DocumentError::Damaged { what: path.into() }),
            ),
        );
    }
    list.publish(cache, &root).unwrap();
    let snapshot = DocumentSnapshot::load(cache, &root);
    let mut changes = DocumentList::default();
    changes
        .entries
        .insert("a.docx".into(), entry(unix_stamp(), None));
    changes.entries.insert(
        "b.docx".into(),
        entry(
            unix_stamp(),
            Some(DocumentError::ReaderEnded {
                what: "new document".into(),
            }),
        ),
    );
    snapshot.publish_updates(cache, &root, &changes).unwrap();
    assert_eq!(snapshot.0.as_ref().unwrap().decoded.load(Relaxed), 0);
    list.entries.append(&mut changes.entries);
    assert_eq!(
        serde_json::to_vec(&load(cache, &root).unwrap()).unwrap(),
        serde_json::to_vec(&list).unwrap()
    );
}
