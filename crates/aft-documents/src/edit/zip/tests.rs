use std::io::Read;

use super::*;

fn int(out: &mut Vec<u8>, value: u64, width: usize) {
    out.extend_from_slice(&value.to_le_bytes()[..width]);
}

// Hand-assemble a tiny two-entry ZIP so the tests can inspect its exact
// descriptors, extra data, comments and ZIP64 offsets rather than assuming a
// generic ZIP writer happened to emit the combinations we want to protect.
fn fixture(wide: bool, signed_descriptor: bool) -> (Vec<u8>, Vec<u8>) {
    let mut bytes = Vec::new();
    let mut central = Vec::new();
    let mut untouched = Vec::new();
    let version = if wide { 45 } else { 20 };
    for (name, data) in [
        ("edit.xml", b"old".as_slice()),
        ("keep.xml", b"keep".as_slice()),
    ] {
        let start = bytes.len();
        let mut crc = Crc::new();
        crc.update(data);
        let crc = u64::from(crc.sum());
        let flags = 0x0808;
        let size = data.len() as u64;
        let sentinel = if wide { u64::from(u32::MAX) } else { 0 };
        for (value, width) in [
            (0x0403_4b50, 4),
            (version, 2),
            (flags, 2),
            (0, 2),
            (0x1234, 2),
            (0x5121, 2),
            (0, 4),
            (sentinel, 4),
            (sentinel, 4),
            (name.len() as u64, 2),
            (if wide { 20 } else { 0 }, 2),
        ] {
            int(&mut bytes, value, width);
        }
        bytes.extend_from_slice(name.as_bytes());
        if wide {
            for (value, width) in [(1, 2), (16, 2), (size, 8), (size, 8)] {
                int(&mut bytes, value, width);
            }
        }
        bytes.extend_from_slice(data);
        if signed_descriptor {
            int(&mut bytes, 0x0807_4b50, 4);
        }
        int(&mut bytes, crc, 4);
        int(&mut bytes, size, if wide { 8 } else { 4 });
        int(&mut bytes, size, if wide { 8 } else { 4 });
        if name == "keep.xml" {
            untouched = bytes[start..].to_vec();
        }
        let directory_sizes = if wide { sentinel } else { size };
        let directory_offset = if wide { sentinel } else { start as u64 };
        for (value, width) in [
            (0x0201_4b50, 4),
            (version, 2),
            (version, 2),
            (flags, 2),
            (0, 2),
            (0x1234, 2),
            (0x5121, 2),
            (crc, 4),
            (directory_sizes, 4),
            (directory_sizes, 4),
            (name.len() as u64, 2),
            (if wide { 28 } else { 0 }, 2),
            (2, 2),
            (0, 2),
            (0, 2),
            (0, 4),
            (directory_offset, 4),
        ] {
            int(&mut central, value, width);
        }
        central.extend_from_slice(name.as_bytes());
        if wide {
            for (value, width) in [(1, 2), (24, 2), (size, 8), (size, 8), (start as u64, 8)] {
                int(&mut central, value, width);
            }
        }
        central.extend_from_slice(b"ok");
    }
    let start = bytes.len() as u64;
    let size = central.len() as u64;
    bytes.extend_from_slice(&central);
    if wide {
        for (value, width) in [
            (0x0606_4b50, 4),
            (44, 8),
            (45, 2),
            (45, 2),
            (0, 4),
            (0, 4),
            (2, 8),
            (2, 8),
            (size, 8),
            (start, 8),
            (0x0706_4b50, 4),
            (0, 4),
            (start + size, 8),
            (1, 4),
        ] {
            int(&mut bytes, value, width);
        }
    }
    let count = if wide { u16::MAX as u64 } else { 2 };
    let (size, start) = if wide {
        (u32::MAX as u64, u32::MAX as u64)
    } else {
        (size, start)
    };
    for (value, width) in [
        (0x0605_4b50, 4),
        (0, 4),
        (count, 2),
        (count, 2),
        (size, 4),
        (start, 4),
        (7, 2),
    ] {
        int(&mut bytes, value, width);
    }
    bytes.extend_from_slice(b"comment");
    (bytes, untouched)
}

#[test]
fn removal_preserves_other_records_and_updates_entry_counts() {
    for wide in [false, true] {
        let (original, untouched) = fixture(wide, true);
        let output = replace_and_remove(
            &original,
            BTreeMap::new(),
            BTreeSet::from(["edit.xml".into()]),
            original.len() as u64,
        )
        .unwrap();
        assert!(output.starts_with(&untouched));
        let mut archive = ::zip::ZipArchive::new(Cursor::new(&output)).unwrap();
        assert_eq!(archive.len(), 1);
        let mut text = String::new();
        archive
            .by_name("keep.xml")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "keep");
    }
}

#[test]
fn replacements_keep_descriptors_zip64_offsets_flags_names_and_times() {
    for wide in [false, true] {
        for signature in [false, true] {
            let (archive, untouched) = fixture(wide, signature);
            let replacement = b"longer replacement";
            let edited = replace(
                &archive,
                BTreeMap::from([("edit.xml".into(), replacement.to_vec())]),
                1 << 20,
            )
            .unwrap();
            assert!(edited.ends_with(b"comment"));
            let old = Directory::read(&archive).unwrap();
            let new = Directory::read(&edited).unwrap();
            let at = new.records[1].local;
            assert_ne!(old.records[1].local, at);
            assert_eq!(&edited[at..new.start], untouched);
            let mut reader = ::zip::ZipArchive::new(Cursor::new(edited.as_slice())).unwrap();
            let mut file = reader.by_name("edit.xml").unwrap();
            let mut text = Vec::new();
            file.read_to_end(&mut text).unwrap();
            assert_eq!(text, replacement);
            assert_eq!(old.records[0].flags, new.records[0].flags);
            let local = Local::read(&edited[..at], &new.records[0]).unwrap();
            let (descriptor, width) = local.descriptor.unwrap();
            assert_eq!(descriptor - local.data.end, if signature { 4 } else { 0 });
            assert_eq!(width, if wide { 8 } else { 4 });
        }
    }
}
