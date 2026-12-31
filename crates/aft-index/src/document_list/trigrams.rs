use crate::pattern_compile::CompiledPattern;

const BITS: usize = 4096;
const HEX: &[u8; 16] = b"0123456789abcdef";

fn bit(bytes: &[u8]) -> usize {
    let value = u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]);
    (value.wrapping_mul(0x9e37_79b9) >> (32 - BITS.ilog2())) as usize
}

/// A compact, Unicode-folded membership filter. Include part labels because
/// search scores them even when the document doesn't print them in its body.
pub(super) fn of_document(document: &aft_documents::DocumentText) -> String {
    let labels = document.parts.iter().map(|part| part.label.as_str());
    of_fields(std::iter::once(document.text.as_str()).chain(labels))
}

fn of_fields<'a>(fields: impl IntoIterator<Item = &'a str>) -> String {
    let mut nibbles = [0; BITS / 4];
    for text in fields {
        let folded = aft_documents::fold::text(text);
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
