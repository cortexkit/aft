use std::borrow::Cow;

const MAX_FORMULA: usize = 64;

/// The model writes units such as m² and 10⁹/L as small TeX formulas. Write the
/// ones that are only raised digits as the page shows them, so that a search
/// finds them and the digits aren't taken for numbers of their own.
pub(super) fn plain(text: &str) -> Cow<'_, str> {
    if !text.contains("^{") {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('$') {
        let after = &rest[start + 1..];
        let formula = after
            .find('$')
            .filter(|&end| end <= MAX_FORMULA)
            .and_then(|end| Some((raised(&after[..end])?, end)));
        if let Some((formula, end)) = formula {
            out.push_str(&rest[..start]);
            out.push_str(&formula);
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[..=start]);
            rest = after;
        }
    }
    out.push_str(rest);
    out.into()
}

/// None for anything but letters, digits and a few signs with raised digits:
/// a price such as "$5 and $6" isn't a formula.
fn raised(mut formula: &str) -> Option<String> {
    let mut out = String::new();
    let mut found = false;
    while let Some(ch) = formula.chars().next() {
        if let Some(rest) = formula.strip_prefix("^{") {
            let (digits, rest) = rest.split_once('}')?;
            if digits.is_empty() {
                return None;
            }
            for digit in digits.chars() {
                out.push(match digit {
                    '0' => '⁰',
                    '1' => '¹',
                    '2' => '²',
                    '3' => '³',
                    '4' => '⁴',
                    '5' => '⁵',
                    '6' => '⁶',
                    '7' => '⁷',
                    '8' => '⁸',
                    '9' => '⁹',
                    '-' => '⁻',
                    _ => return None,
                });
            }
            found = true;
            formula = rest;
        } else if ch.is_alphanumeric() || matches!(ch, ' ' | '/' | '.' | ',') {
            out.push(ch);
            formula = &formula[ch.len_utf8()..];
        } else {
            return None;
        }
    }
    found.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_model_formulas_become_units_and_prices_stay() {
        for (text, expected) in [
            ("6,40 $m^{2}$", "6,40 m²"),
            ("11.86 | $10^{9}/L$ | $10^{-3}$", "11.86 | 10⁹/L | 10⁻³"),
            ("$5 and $6", "$5 and $6"),
            ("$5 for $m^{2}$", "$5 for m²"),
            ("$x^{n}$ and $\\frac{1}{2}$", "$x^{n}$ and $\\frac{1}{2}$"),
            ("$a^{2", "$a^{2"),
        ] {
            assert_eq!(plain(text), expected);
        }
    }
}
