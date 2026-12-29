use std::io::Write;

/// A standards-compliant ZIP with a large unrelated stored entry, followed by
/// a small deflated library. The test can distinguish suffix/ranges from GET.
pub(super) fn zip(name: &str, library: &[u8]) -> Vec<u8> {
    let mut deflate = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
    deflate.write_all(library).unwrap();
    let compressed = deflate.finish().unwrap();
    let unrelated = vec![b'x'; 256 * 1024];
    let mut zip = Vec::new();
    let mut central = Vec::new();
    add(
        &mut zip,
        &mut central,
        b"other-runtime",
        0,
        &unrelated,
        &unrelated,
    );
    add(
        &mut zip,
        &mut central,
        name.as_bytes(),
        8,
        library,
        &compressed,
    );
    let offset = zip.len() as u32;
    zip.extend_from_slice(&central);
    zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    for field in [0u16, 0, 2, 2] {
        zip.extend_from_slice(&field.to_le_bytes());
    }
    zip.extend_from_slice(&(central.len() as u32).to_le_bytes());
    zip.extend_from_slice(&offset.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip
}

fn add(
    zip: &mut Vec<u8>,
    central: &mut Vec<u8>,
    name: &[u8],
    method: u16,
    data: &[u8],
    packed: &[u8],
) {
    let offset = zip.len() as u32;
    let crc = crc32fast::hash(data);
    zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    central.extend_from_slice(&20u16.to_le_bytes());
    for header in [&mut *zip, &mut *central] {
        for field in [20u16, 0, method, 0, 0x21] {
            header.extend_from_slice(&field.to_le_bytes());
        }
        for field in [crc, packed.len() as u32, data.len() as u32] {
            header.extend_from_slice(&field.to_le_bytes());
        }
        header.extend_from_slice(&(name.len() as u16).to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes());
    }
    zip.extend_from_slice(name);
    zip.extend_from_slice(packed);
    // Comment length, starting disk number, internal and external attributes.
    central.extend_from_slice(&[0; 10]);
    central.extend_from_slice(&offset.to_le_bytes());
    central.extend_from_slice(name);
}
