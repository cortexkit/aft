//! Unicode word boundaries and a substring-preserving search fold.

use std::borrow::Cow;

use icu_casemap::CaseMapperBorrowed;
use icu_normalizer::DecomposingNormalizerBorrowed;
use icu_properties::{
    props::{GeneralCategory, GeneralCategoryGroup},
    CodePointMapData,
};
use unicode_segmentation::UnicodeSegmentation;

/// Fold a literal independently of the characters on either side of it. Do not
/// compose the result: a combining mark across a substring boundary must not
/// change the bytes produced by its neighbors.
pub fn text(value: &str) -> Cow<'_, str> {
    if value.is_ascii() {
        return if value.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(value.to_ascii_lowercase())
        } else {
            Cow::Borrowed(value)
        };
    }
    let cased = CaseMapperBorrowed::new().fold_string(value);
    let category = CodePointMapData::<GeneralCategory>::new();
    let nfd = DecomposingNormalizerBorrowed::new_nfd();
    let mut folded = String::with_capacity(cased.len());
    let mut scalar = [0; 4];
    for ch in cased.chars() {
        if ch.is_ascii() {
            folded.push(ch);
            continue;
        }
        let decomposed = nfd.normalize(ch.encode_utf8(&mut scalar));
        folded.extend(decomposed.chars().filter_map(|ch| {
            (!GeneralCategoryGroup::Mark.contains(category.get(ch))).then_some(if ch == 'ı' {
                'i'
            } else {
                ch
            })
        }));
    }
    Cow::Owned(folded)
}

/// Visit words at Unicode word boundaries, with overlapping bigrams in Han or kana
/// text. A run containing just one such character yields that character.
pub fn words<'a>(text: &'a str, mut emit: impl FnMut(&'a str)) {
    if text.is_ascii() {
        // Whitespace is a word boundary. Most chunks are just one word with
        // punctuation at an edge; the general iterator handles joins such as
        // "don't", "3.14", and "example.org".
        for chunk in text.split_ascii_whitespace() {
            let core = chunk.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_');
            if core
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                if core.bytes().any(|byte| byte.is_ascii_alphanumeric()) {
                    emit(core);
                }
            } else {
                chunk.unicode_words().for_each(&mut emit);
            }
        }
        return;
    }
    let mut start = 0;
    let mut east = false;
    for (offset, ch) in text.char_indices() {
        let next = east_asian(ch);
        if east != next {
            emit_run(&text[start..offset], east, &mut emit);
            start = offset;
            east = next;
        }
    }
    emit_run(&text[start..], east, &mut emit);
}

pub fn word_count(value: &str) -> usize {
    let mut count = 0;
    words(&text(value), |_| count += 1);
    count
}

pub(crate) fn east_asian(ch: char) -> bool {
    use icu_properties::{props::Script, CodePointMapData};
    matches!(
        CodePointMapData::<Script>::new().get(ch),
        Script::Han | Script::Hiragana | Script::Katakana
    ) || matches!(ch, 'ー' | 'ｰ')
}

fn emit_run<'a>(run: &'a str, east: bool, emit: &mut impl FnMut(&'a str)) {
    if !east {
        run.unicode_words().for_each(emit);
        return;
    }
    let mut indices = run.char_indices();
    let first = indices.next().expect("CJK run is nonempty");
    let Some(mut previous) = indices.next() else {
        emit(run);
        return;
    };
    let mut start = first.0;
    for current in indices {
        emit(&run[start..current.0]);
        start = previous.0;
        previous = current;
    }
    emit(&run[start..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_preserves_every_character_aligned_substring() {
        let sample = "A\u{315}\u{300} café İIıi ßẞ ſ K ﬁ ﬃ ΚΏΣ 한";
        let folded = text(sample);
        let boundaries: Vec<_> = sample
            .char_indices()
            .map(|(i, _)| i)
            .chain([sample.len()])
            .collect();
        for (i, &start) in boundaries.iter().enumerate() {
            for &end in &boundaries[i..] {
                assert!(folded.contains(text(&sample[start..end]).as_ref()));
            }
        }
        assert_eq!(text("İIıi Straße ﬁancé ΟΣ"), "iiii strasse fiance οσ");
    }

    #[test]
    fn words_use_unicode_boundaries_and_overlapping_east_asian_pairs() {
        let mut tokens = Vec::new();
        words("kira'nin—ενοίκιο 契約書 ローン 租", |word| {
            tokens.push(word.to_owned())
        });
        assert_eq!(
            tokens,
            ["kira'nin", "ενοίκιο", "契約", "約書", "ロー", "ーン", "租"]
        );
    }

    #[test]
    fn ascii_chunks_agree_with_unicode_word_boundaries() {
        let text =
            "__ ._X_. $45.25, don't 'hello' x_y café www.example.com x:y\x0by -line-in-line-";
        let text = text.replace("café", "cafe");
        let mut fast = Vec::new();
        words(&text, |word| fast.push(word));
        assert_eq!(fast, text.unicode_words().collect::<Vec<_>>());
        for separator in 0..=127u8 {
            let text = format!("{}foo{0}foo{0}", separator as char);
            let mut fast = Vec::new();
            words(&text, |word| fast.push(word));
            assert_eq!(
                fast,
                text.unicode_words().collect::<Vec<_>>(),
                "separator {separator}"
            );
        }
    }
}
