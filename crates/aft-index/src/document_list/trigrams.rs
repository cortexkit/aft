use crate::pattern_compile::CompiledPattern;

const BITS: usize = 4096;
const HEX: &[u8; 16] = b"0123456789abcdef";

fn bit(bytes: &[u8]) -> usize {
    let value = u32::from_be_bytes([
        0,
        bytes[0].to_ascii_lowercase(),
        bytes[1].to_ascii_lowercase(),
        bytes[2].to_ascii_lowercase(),
    ]);
    (value.wrapping_mul(0x9e37_79b9) >> (32 - BITS.ilog2())) as usize
}

/// A compact, ASCII-folded membership filter. Collisions can only make grep
/// load extra text; the filter cannot rule out a matching literal.
pub(super) fn of_text(text: &str) -> String {
    let mut nibbles = [0; BITS / 4];
    for window in text.as_bytes().windows(3) {
        let bit = bit(window);
        nibbles[bit / 4] |= 1 << (bit % 4);
    }
    nibbles
        .into_iter()
        .map(|nibble| HEX[nibble] as char)
        .collect()
}

/// Regexes and short literals always go to the matcher. ASCII folding agrees
/// with the literal matcher; Unicode-insensitive matching uses regex instead.
pub fn for_pattern(pattern: &CompiledPattern) -> Vec<usize> {
    let CompiledPattern::Literal(literal) = pattern else {
        return Vec::new();
    };
    let mut visited = [false; BITS];
    literal
        .needle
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
    fn document_trigrams_retain_unicode_and_fold_only_ascii() {
        let saved = of_text("Entries un café\nBudget approval");
        let required = |needle: &str| {
            for_pattern(&CompiledPattern::Literal(LiteralSearch {
                needle: needle.as_bytes().to_vec(),
                case_insensitive_ascii: true,
            }))
        };
        for needle in ["CAFé", "budget", "un", "Budget approval"] {
            assert!(may_match(&saved, &required(needle)), "{needle}");
        }
        assert!(!may_match(&saved, &required("missing invoice")));
        assert!(may_match("broken", &required("missing invoice")));
    }
}
