use std::borrow::Cow;

use icu_normalizer::ComposingNormalizerBorrowed;
use icu_properties::props::{
    CanonicalCombiningClass, ExtendedPictographic, GraphemeExtend, JoiningType,
};
use icu_properties::{CodePointMapData, CodePointSetData};

pub fn nfc(text: &str) -> Cow<'_, str> {
    ComposingNormalizerBorrowed::new_nfc().normalize(text)
}

pub(crate) fn text(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    let invisible = [
        '\u{ad}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}',
    ];
    if !text.contains(invisible) {
        return nfc(text);
    }
    let mut clean = String::with_capacity(text.len());
    let mut copied = 0;
    for (index, ch) in text.match_indices(invisible) {
        let end = index + ch.len();
        let left = &text[..index];
        let right = &text[end..];
        if ch == "\u{ad}" || (inside_word(left, right) && !meaningful_join(ch, left, right)) {
            clean.push_str(&text[copied..index]);
            copied = end;
        }
    }
    clean.push_str(&text[copied..]);
    Cow::Owned(nfc(&clean).into_owned())
}

fn inside_word(left: &str, right: &str) -> bool {
    let word =
        |ch: char| ch.is_alphanumeric() || CodePointSetData::new::<GraphemeExtend>().contains(ch);
    let skip = |ch: &char| {
        matches!(
            ch,
            '\u{ad}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}'
        )
    };
    left.chars().rev().skip_while(skip).next().is_some_and(word)
        && right.chars().skip_while(skip).next().is_some_and(word)
}

fn meaningful_join(ch: &str, left: &str, right: &str) -> bool {
    if !matches!(ch, "\u{200c}" | "\u{200d}") {
        return false;
    }
    // Indic virama sequences and joined scripts need these controls to render
    // the intended letter forms. A pictographic join can span modifiers.
    let combining = CodePointMapData::<CanonicalCombiningClass>::new();
    if left
        .chars()
        .next_back()
        .is_some_and(|c| combining.get(c) == CanonicalCombiningClass::Virama)
    {
        return true;
    }
    let joining = CodePointMapData::<JoiningType>::new();
    let visible = |kind: &JoiningType| *kind != JoiningType::Transparent;
    let before = left.chars().rev().map(|c| joining.get(c)).find(visible);
    let after = right.chars().map(|c| joining.get(c)).find(visible);
    if matches!(
        before,
        Some(JoiningType::DualJoining | JoiningType::LeftJoining)
    ) && matches!(
        after,
        Some(JoiningType::DualJoining | JoiningType::RightJoining)
    ) {
        return true;
    }
    let picture = CodePointSetData::new::<ExtendedPictographic>();
    let extend = CodePointSetData::new::<GraphemeExtend>();
    ch == "\u{200d}"
        && left
            .chars()
            .rev()
            .find(|&c| !extend.contains(c))
            .is_some_and(|c| picture.contains(c))
        && right.chars().next().is_some_and(|c| picture.contains(c))
}
