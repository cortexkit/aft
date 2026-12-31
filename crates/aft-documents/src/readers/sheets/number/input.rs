use super::{affix, date_format, digit_pattern, formatted, locale, percent_count, sections};
use crate::EditRefusal;

pub(in crate::readers::sheets) fn parse(
    text: &str,
    style: Option<&str>,
    epoch: bool,
) -> Result<Option<f64>, EditRefusal> {
    let style = style.filter(|code| code.len() <= 256);
    let mut result = plain(text);
    if let Some(style) = style {
        if let Some(serial) = iso(text).and_then(|date| serial(date, epoch)) {
            if sections(style)
                .next()
                .and_then(locale)
                .is_some_and(|(pattern, german)| {
                    date_format(serial, &pattern, epoch, german).is_some()
                })
            {
                return Ok(Some(serial));
            }
        }
        for (index, section) in sections(style).enumerate() {
            if index >= 3 {
                break;
            }
            let Some((pattern, german)) = locale(section) else {
                continue;
            };
            let candidates = [
                styled(text, &pattern, german, index == 1),
                text.strip_prefix('-')
                    .filter(|_| index == 0)
                    .and_then(|body| styled(body, &pattern, german, true)),
                shown_date(text, &pattern, german).and_then(|date| serial(date, epoch)),
            ];
            for candidate in candidates.into_iter().flatten() {
                if formatted(candidate, style, epoch).as_deref() != Some(text) {
                    continue;
                }
                if let Some(first) = result.filter(|first| *first != candidate) {
                    return Err(EditRefusal::AmbiguousNumber {
                        first_bits: first.to_bits(),
                        second_bits: candidate.to_bits(),
                    });
                }
                result = Some(candidate);
            }
        }
    }
    Ok(result)
}

fn plain(text: &str) -> Option<f64> {
    let (spelling, scale) = text
        .strip_suffix('%')
        .map_or((text, 1.0), |value| (value, 100.0));
    let value = spelling.parse::<f64>().ok()? / scale;
    value.is_finite().then_some(value)
}

fn styled(text: &str, pattern: &str, german: bool, negative: bool) -> Option<f64> {
    let (prefix, digits, suffix) = digit_pattern(pattern)?;
    let prefix_text = affix(prefix)?;
    let suffix_text = affix(suffix)?;
    let core = text
        .strip_prefix(&prefix_text)?
        .strip_suffix(&suffix_text)?;
    if !core
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'.' | b','))
    {
        return None;
    }
    let european =
        german || matches!((digits.rfind('.'), digits.rfind(',')), (Some(a), Some(b)) if a < b);
    let (group, decimal) = if european { ('.', ',') } else { (',', '.') };
    // The forward formatter checks grouping, precision, affixes and the chosen
    // positive/negative section before this spelling is accepted.
    let decimal_text = core.replace(group, "").replace(decimal, ".");
    let scale = 100f64.powi(percent_count(prefix)? + percent_count(suffix)?);
    let candidate = decimal_text.parse::<f64>().ok()? / scale;
    candidate
        .is_finite()
        .then_some(if negative { -candidate } else { candidate })
}

fn iso(text: &str) -> Option<(u32, u32, u32)> {
    let (year, rest) = text.split_once('-')?;
    let (month, day) = rest.split_once('-')?;
    if [year.len(), month.len(), day.len()] != [4, 2, 2]
        || !text.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    Some((year.parse().ok()?, month.parse().ok()?, day.parse().ok()?))
}

fn shown_date(mut text: &str, pattern: &str, german: bool) -> Option<(u32, u32, u32)> {
    let mut fields = [None; 3];
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        let field = match ch.to_ascii_lowercase() {
            'y' => 0,
            'm' => 1,
            'd' => 2,
            '.' | '/' | '-' | ',' | ' ' => {
                text = text.strip_prefix(if german && ch == '/' { '.' } else { ch })?;
                continue;
            }
            _ => return None,
        };
        let mut width = 1;
        while chars
            .next_if(|next| next.eq_ignore_ascii_case(&ch))
            .is_some()
        {
            width += 1;
        }
        if (field == 0 && width != 4) || (field != 0 && width > 2) || fields[field].is_some() {
            return None;
        }
        let len = text.bytes().take_while(u8::is_ascii_digit).count();
        if len < width || len > if field == 0 { 4 } else { 2 } {
            return None;
        }
        fields[field] = text[..len].parse().ok();
        text = &text[len..];
    }
    if !text.is_empty() {
        return None;
    }
    Some((fields[0]?, fields[1]?, fields[2]?))
}

fn serial((year, month, day): (u32, u32, u32), epoch: bool) -> Option<f64> {
    if !epoch && (year, month, day) == (1900, 2, 29) {
        return Some(60.0);
    }
    let base = if epoch { 1904 } else { 1900 };
    if !(base..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [
        31,
        28 + u32::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day == 0 || day > months[month as usize - 1] {
        return None;
    }
    let previous = year - 1;
    let leaps = |y| y / 4 - y / 100 + y / 400;
    let days = (year - base) * 365 + leaps(previous) - leaps(base - 1)
        + months[..month as usize - 1].iter().sum::<u32>()
        + day;
    Some(f64::from(if epoch {
        days - 1
    } else {
        days + u32::from((year, month) > (1900, 2))
    }))
}
