use std::borrow::Cow;
use std::fmt::Write;

use calamine::{DataRef, ExcelDateTime, ExcelDateTimeType};

pub(super) mod input;

pub(super) fn display<'a>(
    value: &'a DataRef<'_>,
    style: Option<&str>,
    epoch_1904: bool,
) -> Cow<'a, str> {
    match value {
        DataRef::Empty => "".into(),
        DataRef::String(s) | DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => s.as_str().into(),
        DataRef::SharedString(s) => (*s).into(),
        DataRef::Bool(true) => "TRUE".into(),
        DataRef::Bool(false) => "FALSE".into(),
        DataRef::Error(err) => err.to_string().into(),
        DataRef::Int(n) => style
            .and_then(|s| formatted(*n as f64, s, epoch_1904))
            .unwrap_or_else(|| n.to_string())
            .into(),
        DataRef::Float(n) => style
            .and_then(|s| formatted(*n, s, epoch_1904))
            .unwrap_or_else(|| n.to_string())
            .into(),
        DataRef::DateTime(date) => {
            let n = date.as_f64();
            style
                .and_then(|s| formatted(n, s, epoch_1904))
                .unwrap_or_else(|| {
                    if style.is_some() {
                        return n.to_string();
                    }
                    let pattern = if date.is_duration() {
                        "[h]:mm:ss"
                    } else if n < 1.0 {
                        "hh:mm:ss"
                    } else if n.fract() == 0.0 {
                        "yyyy-mm-dd"
                    } else {
                        "yyyy-mm-dd hh:mm:ss"
                    };
                    date_format(n, pattern, epoch_1904, false).unwrap_or_else(|| n.to_string())
                })
                .into()
        }
    }
}

fn formatted(n: f64, code: &str, epoch: bool) -> Option<String> {
    if !n.is_finite() || code.len() > 256 || code.eq_ignore_ascii_case("general") {
        return None;
    }
    let mut sections = sections(code);
    let first = sections.next()?;
    let second = sections.next();
    let third = sections.next();
    let (n, section) = match (second, third) {
        (Some(negative), _) if n < 0.0 => (-n, negative),
        (_, Some(zero)) if n == 0.0 => (n, zero),
        _ => (n, first),
    };
    let (pattern, german) = locale(section)?;
    if pattern
        .chars()
        .any(|ch| matches!(ch.to_ascii_lowercase(), 'y' | 'd' | 'h' | 'm' | 's'))
        || pattern.contains("m:")
        || pattern.contains(":s")
    {
        if let Some(date) = date_format(n, &pattern, epoch, german) {
            return Some(date);
        }
    }
    number(n, &pattern, german)
}

fn sections(code: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    code.split(move |ch| {
        if escaped {
            escaped = false;
            return false;
        }
        match ch {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            ';' if !quoted => return true,
            _ => {}
        }
        false
    })
}

fn locale(code: &str) -> Option<(String, bool)> {
    let mut pattern = String::new();
    let mut german = false;
    let mut rest = code;
    while let Some((before, after)) = rest.split_once('[') {
        let (directive, next) = after.split_once(']')?;
        pattern.push_str(before);
        if let Some(currency) = directive.strip_prefix('$') {
            let (symbol, language) = currency.rsplit_once('-').unwrap_or((currency, ""));
            german |= matches!(
                language.to_ascii_lowercase().as_str(),
                "407" | "0407" | "de-de" | "807" | "c07"
            );
            if !symbol.is_empty() {
                write!(pattern, "\"{symbol}\"").ok()?;
            }
        } else if matches!(
            directive.to_ascii_lowercase().as_str(),
            "h" | "hh" | "m" | "mm" | "s" | "ss"
        ) {
            write!(pattern, "[{directive}]").ok()?;
        } else if !matches!(
            directive.to_ascii_lowercase().as_str(),
            "red" | "black" | "blue" | "green" | "white" | "yellow" | "magenta" | "cyan"
        ) {
            return None;
        }
        rest = next;
    }
    pattern.push_str(rest);
    Some((pattern, german))
}

fn digit_pattern(code: &str) -> Option<(&str, &str, &str)> {
    let mut literal = false;
    let mut escaped = false;
    let mut places = code.char_indices().filter_map(|(i, ch)| {
        if escaped {
            escaped = false;
            return None;
        }
        match ch {
            '\\' | '_' | '*' if !literal => escaped = true,
            '"' => literal = !literal,
            '#' | '0' if !literal => return Some(i),
            _ => {}
        }
        None
    });
    let first = places.next()?;
    let last = places.last().unwrap_or(first);
    Some((&code[..first], &code[first..=last], &code[last + 1..]))
}

fn number(n: f64, code: &str, german: bool) -> Option<String> {
    let Some((prefix, digits, suffix)) = digit_pattern(code) else {
        return affix(code);
    };
    if !digits
        .bytes()
        .all(|b| matches!(b, b'0' | b'#' | b'.' | b','))
        || suffix.starts_with([',', '.'])
    {
        return None;
    }
    let decimal_in_format =
        if digits.contains('.') && digits.contains(',') && digits.rfind(',') > digits.rfind('.') {
            ','
        } else {
            '.'
        };
    let group_in_format = if decimal_in_format == '.' { ',' } else { '.' };
    let european_separators = german || decimal_in_format == ',';
    let (integer, fractional) = digits.split_once(decimal_in_format).unwrap_or((digits, ""));
    let min_digits = integer.bytes().filter(|&b| b == b'0').count();
    let decimals = fractional.len();
    let min_decimals = fractional.bytes().filter(|&b| b == b'0').count();
    if decimals > 15 || min_digits > 50 || !fractional.bytes().all(|b| matches!(b, b'0' | b'#')) {
        return None;
    }
    let scale = percent_count(prefix)? + percent_count(suffix)?;
    let value = n.abs() * 100f64.powi(scale);
    if !value.is_finite() {
        return None;
    }
    let fixed = format!("{value:.decimals$}");
    let (whole, fraction) = fixed.split_once('.').unwrap_or((&fixed, ""));
    let whole = if whole == "0" && min_digits == 0 && !fraction.is_empty() {
        ""
    } else {
        whole
    };
    let zeroes = min_digits.saturating_sub(whole.len());
    let width = zeroes + whole.len();
    let fraction = &fraction[..fraction.trim_end_matches('0').len().max(min_decimals)];
    let mut out = String::new();
    if n < 0.0 {
        out.push('-');
    }
    out.push_str(&affix(prefix)?);
    for (i, digit) in std::iter::repeat_n('0', zeroes)
        .chain(whole.chars())
        .enumerate()
    {
        if i > 0 && (width - i) % 3 == 0 && integer.contains(group_in_format) {
            out.push(if european_separators { '.' } else { ',' });
        }
        out.push(digit);
    }
    if !fraction.is_empty() {
        out.push(if european_separators { ',' } else { '.' });
        out.push_str(fraction);
    }
    out.push_str(&affix(suffix)?);
    Some(out)
}

fn percent_count(code: &str) -> Option<i32> {
    let mut quoted = false;
    let mut chars = code.chars();
    let mut count = 0;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '\\' | '_' | '*' if !quoted => {
                chars.next()?;
            }
            '%' if !quoted => count += 1,
            _ => {}
        }
    }
    Some(count)
}

fn affix(code: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = code.chars();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '\\' if !quoted => out.push(chars.next()?),
            '_' | '*' if !quoted => {
                chars.next()?;
            }
            ch if quoted
                || matches!(
                    ch,
                    ' ' | '%' | '-' | '+' | '(' | ')' | '$' | '€' | '£' | '¥'
                ) =>
            {
                out.push(ch)
            }
            _ => return None,
        }
    }
    (!quoted).then_some(out)
}

fn date_format(n: f64, pattern: &str, epoch: bool, german: bool) -> Option<String> {
    if !(0.0..=2_958_465.0).contains(&n) {
        return None;
    }
    let (year, month, day, hour, minute, second, millis) =
        ExcelDateTime::new(n, ExcelDateTimeType::DateTime, epoch).to_ymd_hms_milli();
    let (year, month, day) = if !epoch && n.trunc() == 60.0 {
        (1900, 2, 29)
    } else {
        (year, month, day)
    };
    let meridiem = pattern.to_ascii_lowercase().contains("am/pm");
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    let mut literal = false;
    let mut prior = ' ';
    let mut has_field = false;
    while let Some(ch) = chars.next() {
        let lower = ch.to_ascii_lowercase();
        match lower {
            '"' => literal = !literal,
            _ if literal => out.push(ch),
            '\\' => out.push(chars.next()?),
            '[' => {
                let unit = chars.next()?.to_ascii_lowercase();
                let width = 1 + usize::from(
                    chars
                        .next_if(|next| next.eq_ignore_ascii_case(&unit))
                        .is_some(),
                );
                if chars.next()? != ']' {
                    return None;
                }
                let time = match unit {
                    'h' => 24.0,
                    'm' => 1440.0,
                    's' => 86400.0,
                    _ => return None,
                };
                write!(out, "{:0width$}", (n * time + 1e-8).floor() as u64).ok()?;
                prior = unit;
                has_field = true;
            }
            'a' if meridiem => {
                for expected in ['m', '/', 'p', 'm'] {
                    if chars.next()?.to_ascii_lowercase() != expected {
                        return None;
                    }
                }
                out.push_str(if hour < 12 { "AM" } else { "PM" });
            }
            'y' | 'm' | 'd' | 'h' | 's' => {
                let mut len = 1;
                while chars
                    .next_if(|next| next.eq_ignore_ascii_case(&ch))
                    .is_some()
                {
                    len += 1;
                }
                let following_seconds = chars
                    .clone()
                    .skip_while(|ch| matches!(ch, ':' | ' '))
                    .next()
                    .is_some_and(|ch| matches!(ch, 's' | 'S'));
                let minutes = lower == 'm' && (prior == 'h' || following_seconds);
                let field = match (lower, len) {
                    ('y', 2) => u32::from(year % 100),
                    ('y', 4) => u32::from(year),
                    ('m', 1..=2) if minutes => u32::from(minute),
                    ('m', 1..=2) => u32::from(month),
                    ('m', 3..=4) => {
                        let names = if german {
                            [
                                "Januar",
                                "Februar",
                                "März",
                                "April",
                                "Mai",
                                "Juni",
                                "Juli",
                                "August",
                                "September",
                                "Oktober",
                                "November",
                                "Dezember",
                            ]
                        } else {
                            [
                                "January",
                                "February",
                                "March",
                                "April",
                                "May",
                                "June",
                                "July",
                                "August",
                                "September",
                                "October",
                                "November",
                                "December",
                            ]
                        };
                        let name = names.get(usize::from(month.checked_sub(1)?))?;
                        if len == 3 {
                            out.extend(name.chars().take(3));
                        } else {
                            out.push_str(name);
                        }
                        prior = lower;
                        has_field = true;
                        continue;
                    }
                    ('d', 1..=2) => u32::from(day),
                    ('h', 1..=2) if meridiem => u32::from((hour + 11) % 12 + 1),
                    ('h', 1..=2) => u32::from(hour),
                    ('s', 1..=2) => u32::from(second),
                    _ => return None,
                };
                write!(out, "{field:0len$}").ok()?;
                prior = lower;
                has_field = true;
            }
            '0' if prior == 's' => {
                let mut len = 1;
                while chars.next_if_eq(&'0').is_some() {
                    len += 1;
                }
                if len > 3 {
                    return None;
                }
                let fragment = format!("{millis:03}");
                out.push_str(fragment.get(..len)?);
            }
            // Excel's unescaped date separator is a locale placeholder. A
            // quoted or backslash-escaped slash was handled as a literal above.
            '/' if german => out.push('.'),
            _ if matches!(ch, '.' | '/' | ':' | ',' | '-' | ' ') => out.push(ch),
            _ => return None,
        }
    }
    (has_field && !literal).then_some(out)
}

pub(super) fn builtin(id: u32) -> Option<&'static str> {
    Some(match id {
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        5 => "$#,##0;($#,##0)",
        6 => "$#,##0;[Red]($#,##0)",
        7 => "$#,##0.00;($#,##0.00)",
        8 => "$#,##0.00;[Red]($#,##0.00)",
        9 => "0%",
        10 => "0.00%",
        14 => "m/d/yy",
        15 => "d-mmm-yy",
        16 => "d-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "m/d/yy h:mm",
        37 => "#,##0;(#,##0)",
        38 => "#,##0;[Red](#,##0)",
        39 => "#,##0.00;(#,##0.00)",
        40 => "#,##0.00;[Red](#,##0.00)",
        45 => "mm:ss",
        46 => "[h]:mm:ss",
        47 => "mm:ss.0",
        49 => "@",
        _ => return None,
    })
}
