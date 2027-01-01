use crate::pattern_compile::CompiledPattern;

pub(super) use aft_documents::trigrams::of_document;
use aft_documents::trigrams::{bit, BITS};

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
