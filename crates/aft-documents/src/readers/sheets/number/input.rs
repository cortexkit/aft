use super::{affix, digit_pattern, formatted, locale, percent_count, sections};
use crate::EditRefusal;

pub(in crate::readers::sheets) fn parse(
    text: &str,
    style: Option<&str>,
    epoch: bool,
    prior_number: bool,
    prior_text: Option<&str>,
) -> Result<Option<f64>, EditRefusal> {
    if style.is_some_and(|code| {
        sections(code)
            .next()
            .is_some_and(|section| section.trim() == "@")
    }) || prior_text.is_some_and(looks_numeric)
    {
        return Ok(None);
    }
    let style = style.filter(|code| code.len() <= 256);
    if let Some((code, kind)) = style.and_then(|code| time_style(code).map(|kind| (code, kind))) {
        let value = time_entry(text, kind, epoch).or_else(|| {
            sections(code)
                .filter_map(locale)
                .find_map(|(pattern, german)| {
                    let serial = serial(shown_date(text, &pattern, german)?, epoch)?;
                    (formatted(serial, code, epoch).as_deref() == Some(text)).then_some(serial)
                })
        });
        if value.is_none()
            && text
                .trim_start()
                .trim_start_matches(['+', '-'])
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
        {
            return Err(match kind {
                TimeStyle::Calendar => EditRefusal::DateEntry,
                TimeStyle::Clock => EditRefusal::TimeEntry,
                TimeStyle::Elapsed(_) => EditRefusal::DurationEntry,
            });
        }
        return Ok(value);
    }
    let mut result = None;
    if let Some(spelling) = spelling(text) {
        if spelling.leading_zero
            || spelling.plus
            || spelling.significant > 15
            || spelling.exponent && !prior_number
        {
            return Ok(None);
        }
        result = scale_number(spelling.body, spelling.scale, spelling.significant);
        if result.is_none() {
            return Ok(None);
        }
    }
    if let Some(style) = style {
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

struct Spelling<'a> {
    body: &'a str,
    scale: f64,
    leading_zero: bool,
    plus: bool,
    exponent: bool,
    significant: usize,
}

fn spelling(text: &str) -> Option<Spelling<'_>> {
    let (body, scale) = text
        .strip_suffix('%')
        .map_or((text, 1.0), |value| (value, 100.0));
    let unsigned = body.strip_prefix(['-', '+']).unwrap_or(body);
    let (mantissa, exponent) = unsigned
        .split_once(['e', 'E'])
        .map_or((unsigned, None), |(left, right)| (left, Some(right)));
    let (whole, fraction) = mantissa
        .split_once('.')
        .map_or((mantissa, None), |(whole, fraction)| {
            (whole, Some(fraction))
        });
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !whole.is_empty() && !digits(whole)
        || fraction.is_some_and(|part| !digits(part))
        || whole.is_empty() && fraction.is_none()
        || exponent.is_some_and(|part| !digits(part.strip_prefix(['+', '-']).unwrap_or(part)))
    {
        return None;
    }
    let significant = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .skip_while(|byte| *byte == b'0')
        .count();
    Some(Spelling {
        body,
        scale,
        leading_zero: whole.len() > 1 && whole.starts_with('0'),
        plus: body.starts_with('+'),
        exponent: exponent.is_some(),
        significant,
    })
}

fn looks_numeric(text: &str) -> bool {
    let text = text.trim();
    if spelling(text).is_some() {
        return true;
    }
    // Text exported from another spreadsheet may already have grouping or a
    // decimal comma. Treat it as numeric-looking without interpreting a value.
    let unsigned = text
        .strip_prefix(['-', '+'])
        .unwrap_or(text)
        .trim_end_matches('%');
    [(',', '.'), ('.', ',')].into_iter().any(|(group, radix)| {
        let (whole, frac) = unsigned
            .split_once(radix)
            .map_or((unsigned, None), |(a, b)| (a, Some(b)));
        let digits =
            |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        let mut chunks = whole.split(group);
        let head = chunks.next().unwrap_or_default();
        digits(head)
            && (!whole.contains(group) || head.len() <= 3)
            && chunks.all(|part| part.len() == 3 && digits(part))
            && frac.is_none_or(digits)
    })
}

fn scale_number(body: &str, scale: f64, significant: usize) -> Option<f64> {
    let value = body.parse::<f64>().ok()? / scale;
    (value.is_normal() || value == 0.0 && significant == 0).then_some(value)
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
    let spelling = spelling(&decimal_text)?;
    if spelling.leading_zero || spelling.significant > 15 {
        return None;
    }
    let candidate = scale_number(&decimal_text, scale, spelling.significant)?;
    Some(if negative { -candidate } else { candidate })
}

#[derive(Clone, Copy)]
enum TimeStyle {
    Calendar,
    Clock,
    Elapsed(char),
}

fn time_style(code: &str) -> Option<TimeStyle> {
    let mut kind = None;
    for (index, section) in sections(code).enumerate() {
        if index == 3 {
            break;
        }
        if section.eq_ignore_ascii_case("general") {
            continue;
        }
        let mut chars = section.chars();
        let mut quoted = false;
        while let Some(ch) = chars.next() {
            match ch.to_ascii_lowercase() {
                '"' => quoted = !quoted,
                _ if quoted => {}
                '\\' | '_' | '*' => {
                    chars.next();
                }
                '[' => {
                    let directive: String = chars
                        .by_ref()
                        .map_while(|ch| (ch != ']').then_some(ch.to_ascii_lowercase()))
                        .collect();
                    if let Some(unit) = match directive.as_str() {
                        "h" | "hh" => Some('h'),
                        "m" | "mm" => Some('m'),
                        "s" | "ss" => Some('s'),
                        _ => None,
                    } {
                        return Some(TimeStyle::Elapsed(unit));
                    }
                }
                'y' | 'd' => kind = Some(TimeStyle::Calendar),
                'h' | 's' => {
                    kind.get_or_insert(TimeStyle::Clock);
                }
                'm' if kind.is_none() => {
                    kind = Some(if section.contains(':') {
                        TimeStyle::Clock
                    } else {
                        TimeStyle::Calendar
                    });
                }
                _ => {}
            }
        }
    }
    kind
}

fn time_entry(text: &str, kind: TimeStyle, epoch: bool) -> Option<f64> {
    if let TimeStyle::Elapsed(unit) = kind {
        return clock(text, Some(unit));
    }
    if let Some((date, time)) = text.split_once(' ') {
        return Some(serial(iso(date)?, epoch)? + clock(time, None)?);
    }
    if matches!(kind, TimeStyle::Calendar) {
        if let Some(date) = iso(text) {
            return serial(date, epoch);
        }
    }
    clock(text, None)
}

fn clock(text: &str, elapsed: Option<char>) -> Option<f64> {
    let (first, rest) = match text.split_once(':') {
        Some(pair) => pair,
        None if elapsed == Some('s') => {
            return Some(f64::from(clock_part(text, 10, u32::MAX)?) / 86400.0)
        }
        None => return None,
    };
    let (second, third) = rest
        .split_once(':')
        .map_or((rest, None), |(m, s)| (m, Some(s)));
    let short = |value: &str| {
        if value.len() != 2 {
            return None;
        }
        clock_part(value, 2, 59)
    };
    let second = short(second)?;
    let seconds = if elapsed == Some('m') && third.is_none() {
        f64::from(clock_part(first, 10, u32::MAX)?) * 60.0 + f64::from(second)
    } else {
        let hours = if elapsed.is_some() {
            clock_part(first, 10, u32::MAX)?
        } else {
            clock_part(first, 2, 23)?
        };
        let seconds = third.map_or(Some(0), short)?;
        f64::from(hours) * 3600.0 + f64::from(second * 60 + seconds)
    };
    Some(seconds / 86400.0)
}

fn clock_part(value: &str, width: usize, max: u32) -> Option<u32> {
    if value.len() > width || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|&value| value <= max)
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
