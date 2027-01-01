use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Comparison<'a> {
    pub(super) before: Vec<&'a str>,
    pub(super) after: Vec<&'a str>,
    reject: bool,
}

impl Comparison<'_> {
    pub(super) fn rejected(&self) -> bool {
        self.reject
    }

    pub(super) fn notice(&self) -> Option<String> {
        if self.before.is_empty() && self.after.is_empty() {
            return None;
        }
        let show = |values: &[&str]| {
            if values.is_empty() {
                "none".into()
            } else {
                values.join(", ")
            }
        };
        Some(format!(
            "Numbers that the first reading saw differently: {} / {}",
            show(&self.before),
            show(&self.after)
        ))
    }
}

pub(super) fn compare<'a>(
    before: impl Iterator<Item = &'a str>,
    after: impl Iterator<Item = &'a str>,
) -> Comparison<'a> {
    let before: Vec<_> = before.flat_map(numbers).collect();
    let after: Vec<_> = after.flat_map(numbers).collect();
    let unmatched = |left: &[(&'a str, String)], right: &[(&'a str, String)]| {
        let mut counts = HashMap::new();
        for (_, key) in right {
            *counts.entry(key).or_insert(0usize) += 1;
        }
        left.iter()
            .filter_map(|(original, key)| match counts.get_mut(key) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    None
                }
                _ => Some(*original),
            })
            .collect::<Vec<_>>()
    };
    let first = unmatched(&before, &after);
    let model = unmatched(&after, &before);
    let differ = first.len().max(model.len());
    Comparison {
        // One difference is named below the table, however few numbers it has.
        // It's often the first reading's: it takes the sign ₴ for a zero.
        reject: differ > 1 && 4 * differ > before.len().max(after.len()),
        before: first,
        after: model,
    }
}

fn digits(text: &str) -> usize {
    text.bytes().take_while(u8::is_ascii_digit).count()
}

fn numbers(mut text: &str) -> impl Iterator<Item = (&str, String)> {
    std::iter::from_fn(move || {
        while let Some(ch) = text.chars().next() {
            let sign = matches!(ch, '-' | '\u{2212}' | '+');
            let prefix = if sign { ch.len_utf8() } else { 0 };
            let first = digits(&text[prefix..]);
            if first == 0 {
                text = &text[ch.len_utf8()..];
                continue;
            }
            let mut end = prefix + first;
            let mut marks = Vec::new();
            let mut all_groups_are_three = true;
            while let Some(sep) = text[end..].chars().next() {
                let grouped = matches!(
                    sep,
                    ' ' | '\u{a0}' | '\u{2009}' | '\u{202f}' | '\'' | '\u{2019}'
                );
                if !grouped && !matches!(sep, '.' | ',') {
                    break;
                }
                let next = end + sep.len_utf8();
                let size = digits(&text[next..]);
                // Only a group of three is evidence that a space or apostrophe
                // belongs to the number rather than separating two fields.
                if size == 0 || (grouped && (size != 3 || first > 3 || !all_groups_are_three)) {
                    break;
                }
                marks.push((end, sep, size));
                all_groups_are_three &= size == 3;
                end = next + size;
            }
            let decimal = marks.last().and_then(|&(index, sep, size)| {
                let earlier_mark = marks
                    .iter()
                    .any(|&(_, other, _)| matches!(other, '.' | ',') && other != sep);
                let oversized_first_group = marks.len() == 1 && first > 3;
                (matches!(sep, '.' | ',') && (size != 3 || earlier_mark || oversized_first_group))
                    .then_some(index)
            });
            let (original, rest) = text.split_at(end);
            text = rest;
            let mut key = String::new();
            if matches!(ch, '-' | '\u{2212}') {
                key.push('-');
            }
            for (index, ch) in original.char_indices() {
                if ch.is_ascii_digit() {
                    key.push(ch);
                } else if Some(index) == decimal {
                    key.push('.');
                }
            }
            return Some((original, key));
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_model_numbers_match_grouping_across_invented_bills() {
        let de = [
            "Rechnung 37",
            "Material 1.240,00 €",
            "Versand 4,25 €",
            "Summe 1.244,25 €",
        ];
        let tr = [
            "Fatura 37",
            "Malzeme ₺1 240,00",
            "Kargo ₺4,25",
            "Toplam ₺1.244,25",
        ];
        let en = [
            "Invoice 37",
            "Materials $1,240.00",
            "Shipping $4.25",
            "Total $1,244.25",
        ];
        for sample in [&de, &tr] {
            let cmp = compare(sample.iter().copied(), en.iter().copied());
            assert!(!cmp.rejected());
            assert_eq!(cmp.notice(), None);
        }
    }

    #[test]
    fn page_model_numbers_keep_decimal_sign_and_multiplicity() {
        let cmp = compare(
            ["12,50", "20", "33", "33"].into_iter(),
            ["1250", "20", "33", "33"].into_iter(),
        );
        assert!(!cmp.rejected());
        assert_eq!(
            cmp.notice().unwrap(),
            "Numbers that the first reading saw differently: 12,50 / 1250"
        );
        let cmp = compare(
            ["-12.50", "20", "33", "33"].into_iter(),
            ["12,50", "20", "33"].into_iter(),
        );
        assert!(cmp.rejected());
        assert_eq!(cmp.before, ["-12.50", "33"]);
        assert_eq!(cmp.after, ["12,50"]);
    }

    #[test]
    fn page_model_numbers_reject_several_differences_above_quarter() {
        assert!(compare(["1", "2", "3"].into_iter(), ["1"].into_iter()).rejected());
        assert!(compare(["1"].into_iter(), ["1", "2", "3"].into_iter()).rejected());
        let cmp = compare(
            ["1 240,00", "4,25", "1244,250"].into_iter(),
            ["1 240,00 ₴", "4,25 ₴", "1 244,25 ₴"].into_iter(),
        );
        assert!(!cmp.rejected());
        assert_eq!(
            cmp.notice().unwrap(),
            "Numbers that the first reading saw differently: 1244,250 / 1 244,25"
        );
        assert!(!compare(["none"].into_iter(), ["none"].into_iter()).rejected());
    }
}
