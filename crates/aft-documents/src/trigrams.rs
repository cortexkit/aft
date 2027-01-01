//! The membership filter shared by the document list and its scan overlays.

use crate::DocumentText;

pub const BITS: usize = 4096;
const HEX: &[u8; 16] = b"0123456789abcdef";

pub fn bit(bytes: &[u8]) -> usize {
    let value = u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]);
    (value.wrapping_mul(0x9e37_79b9) >> (32 - BITS.ilog2())) as usize
}

/// A compact, Unicode-folded membership filter. Include part labels because
/// search scores them even when the document doesn't print them in its body.
pub fn of_document(document: &DocumentText) -> String {
    let labels = document.parts.iter().map(|part| part.label.as_str());
    of_fields(std::iter::once(document.text.as_str()).chain(labels))
}

pub fn of_fields<'a>(fields: impl IntoIterator<Item = &'a str>) -> String {
    let mut nibbles = [0; BITS / 4];
    for text in fields {
        let folded = crate::fold::text(text);
        for window in folded.as_bytes().windows(3) {
            let bit = bit(window);
            nibbles[bit / 4] |= 1 << (bit % 4);
        }
    }
    nibbles
        .into_iter()
        .map(|nibble| HEX[nibble] as char)
        .collect()
}
