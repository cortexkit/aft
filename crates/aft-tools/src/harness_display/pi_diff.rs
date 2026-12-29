use super::opencode_diff::{myers, DELETE, EQUAL, INSERT};
use std::fmt::Write as _;

const CONTEXT: usize = 4;

// Pi compares line tokens including their terminators. Its displayed rows
// strip CR only after the comparison, so a change of newline still appears.
pub(super) fn from_contents(before: &str, after: &str) -> Option<(String, Option<usize>)> {
    let a: Vec<_> = before.split_inclusive('\n').collect();
    let b: Vec<_> = after.split_inclusive('\n').collect();
    let width = (1 + before
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        .max(after.bytes().filter(|&b| b == b'\n').count()))
    .to_string()
    .len();
    let steps = myers(&a, &b)?;
    let mut out = String::new();
    let (mut old, mut new, mut cursor) = (0, 0, 0);
    let mut first = None;
    while cursor < steps.len() {
        let step = steps[cursor];
        let end = cursor + steps[cursor..].iter().take_while(|&&s| s == step).count();
        let len = end - cursor;
        match step {
            INSERT | DELETE => {
                first.get_or_insert(new + 1);
                let (lines, offset, sign) = if step == INSERT {
                    (&b, &mut new, '+')
                } else {
                    (&a, &mut old, '-')
                };
                for line in &lines[*offset..*offset + len] {
                    *offset += 1;
                    row(
                        &mut out,
                        sign,
                        *offset,
                        width,
                        line.strip_suffix('\n').unwrap_or(line),
                    );
                }
            }
            _ => {
                debug_assert_eq!(step, EQUAL);
                let left = if cursor == 0 { 0 } else { CONTEXT.min(len) };
                let right = if end == steps.len() {
                    0
                } else {
                    CONTEXT.min(len - left)
                };
                if left + right != 0 {
                    for i in 0..left {
                        let line = a[old + i];
                        row(
                            &mut out,
                            ' ',
                            old + i + 1,
                            width,
                            line.strip_suffix('\n').unwrap_or(line),
                        );
                    }
                    if left + right < len {
                        let _ = writeln!(out, " {:width$} ...", "");
                    }
                    for i in len - right..len {
                        let line = a[old + i];
                        row(
                            &mut out,
                            ' ',
                            old + i + 1,
                            width,
                            line.strip_suffix('\n').unwrap_or(line),
                        );
                    }
                }
                old += len;
                new += len;
            }
        }
        cursor = end;
    }
    out.pop();
    Some((out, first))
}

fn row(out: &mut String, marker: char, line: usize, width: usize, text: &str) {
    let _ = writeln!(out, "{marker}{line:>width$} {}", text.replace('\r', ""));
}

pub(super) fn from_patch(patch: &str) -> (String, Option<usize>) {
    let mut rows = Vec::new();
    let (mut old, mut new, mut old_end, mut new_end) = (0usize, 0usize, 0usize, 0usize);
    let mut first = None;
    let mut seen_header = false;
    for line in patch.split('\n') {
        if let Some(((o, oc), (n, nc))) = hunk(line) {
            (old, new) = (o, n);
            (old_end, new_end) = (o.saturating_add(oc), n.saturating_add(nc));
            seen_header = true;
            continue;
        }
        let Some((marker, text)) = line
            .as_bytes()
            .first()
            .filter(|b| matches!(b, b' ' | b'+' | b'-'))
            .map(|&b| (b as char, &line[1..]))
        else {
            continue;
        };
        if seen_header && marker != ' ' {
            first.get_or_insert(new.max(1));
        }
        if old >= old_end && new >= new_end {
            continue;
        }
        rows.push((marker, if marker == '+' { new } else { old }, text));
        old = old.saturating_add(usize::from(marker != '+'));
        new = new.saturating_add(usize::from(marker != '-'));
    }
    let width = rows
        .iter()
        .map(|(_, n, _)| *n)
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    let mut out = String::new();
    for (marker, line, text) in rows {
        row(&mut out, marker, line, width, text);
    }
    out.pop();
    (out, first)
}

fn hunk(line: &str) -> Option<((usize, usize), (usize, usize))> {
    let (ranges, _) = line.strip_prefix("@@ -")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    fn range(text: &str) -> Option<(usize, usize)> {
        let (start, count) = text.split_once(',').unwrap_or((text, "1"));
        Some((start.parse().ok()?, count.parse().ok()?))
    }
    Some((range(old)?, range(new)?))
}
