use crate::pattern_compile::CompiledPattern;

pub(super) use aft_documents::trigrams::of_document;
use aft_documents::trigrams::{bit, BITS};

pub(super) const BYTES: usize = BITS / 8;

#[derive(Clone, Copy)]
pub(super) enum Filter<'a> {
    Hex(&'a str),
    Raw(&'a [u8; BYTES]),
}

impl Filter<'_> {
    pub(super) fn may_match(self, required: &[usize]) -> bool {
        match self {
            Self::Hex(saved) => may_match(saved, required),
            Self::Raw(bytes) => required
                .iter()
                .all(|&bit| bytes[bit / 8] & (1 << (bit % 8)) != 0),
        }
    }
}

pub(super) fn decode_hex(saved: &str, bytes: &mut [u8]) -> Option<()> {
    if saved.len() != bytes.len() * 2 {
        return None;
    }
    for (byte, pair) in bytes.iter_mut().zip(saved.as_bytes().chunks_exact(2)) {
        let low = (pair[0] as char).to_digit(16)? as u8;
        let high = (pair[1] as char).to_digit(16)? as u8;
        *byte = low | (high << 4);
    }
    Some(())
}

pub(super) fn to_hex(raw: &[u8]) -> String {
    let hex = b"0123456789abcdef";
    let mut saved = String::with_capacity(raw.len() * 2);
    for &byte in raw {
        saved.push(hex[usize::from(byte & 15)] as char);
        saved.push(hex[usize::from(byte >> 4)] as char);
    }
    saved
}

/// Regexes and short literals always go to the matcher. The folded filter
/// only rejects candidates; the matcher still applies the requested case rules.
pub fn for_pattern(pattern: &CompiledPattern) -> Vec<usize> {
    let CompiledPattern::Literal(literal) = pattern else {
        return Vec::new();
    };
    std::str::from_utf8(&literal.needle)
        .map(|text| for_folded(&aft_documents::fold::text(text)))
        .unwrap_or_default()
}

pub(crate) fn for_folded(text: &str) -> Vec<usize> {
    let mut visited = [false; BITS];
    text.as_bytes()
        .windows(3)
        .filter_map(|window| {
            let bit = bit(window);
            (!std::mem::replace(&mut visited[bit], true)).then_some(bit)
        })
        .collect()
}

pub(super) fn may_match(saved: &str, required: &[usize]) -> bool {
    // The string stores four bits per character. Read only the nibbles the
    // query needs, without decoding it to a new buffer per document.
    saved.len() != BITS / 4
        || required.iter().all(|&bit| {
            (saved.as_bytes()[bit / 4] as char)
                .to_digit(16)
                .is_none_or(|nibble| nibble & (1 << (bit % 4)) != 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern_compile::LiteralSearch;
    use aft_documents::trigrams::of_fields;

    #[test]
    fn document_trigrams_filter_on_folded_unicode() {
        let saved = of_fields(["Entries un café\nİŞ Bütçesi Straße ﬁnances", "Résumé"]);
        let required = |needle: &str| {
            for_pattern(&CompiledPattern::Literal(LiteralSearch {
                needle: needle.as_bytes().to_vec(),
                case_insensitive_ascii: true,
            }))
        };
        for needle in ["CAFE", "un", "ış butcesi", "strasse", "finances", "resume"] {
            assert!(may_match(&saved, &required(needle)), "{needle}");
        }
        assert!(!may_match(&saved, &required("missing invoice")));
        assert!(may_match("broken", &required("missing invoice")));
    }
}
