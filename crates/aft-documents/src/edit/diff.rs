use std::ops::Range;

use aft_base::line_changes::LineChange;

use super::EditRefusal;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Hunk {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

/// Equal lines are anchors; the rest of each hunk pairs from the start in
/// positional order. A deleted or inserted suffix never steals another pair.
pub(crate) fn lines(old: &[&str], new: &[&str]) -> Result<Vec<Hunk>, EditRefusal> {
    hunks(old, new)
}

/// Validate the write caller's coordinates against the exact displayed text.
/// Return the untouched pairs so the writer can compare their original XML.
pub(crate) fn kept_lines(
    old: &[&str],
    new: &[&str],
    changes: &[LineChange],
) -> Result<Vec<(usize, usize)>, EditRefusal> {
    let mut kept = Vec::new();
    let (mut a, mut b) = (0, 0);
    let end = LineChange {
        old: old.len()..old.len(),
        new: new.len()..new.len(),
    };
    for edit in changes.iter().chain(std::iter::once(&end)) {
        let left = old
            .get(a..edit.old.start)
            .ok_or(EditRefusal::ProofStructure)?;
        let right = new
            .get(b..edit.new.start)
            .ok_or(EditRefusal::ProofStructure)?;
        if left != right
            || edit.old.start > edit.old.end
            || edit.new.start > edit.new.end
            || edit.old.end > old.len()
            || edit.new.end > new.len()
        {
            return Err(EditRefusal::ProofStructure);
        }
        kept.extend((a..edit.old.start).zip(b..edit.new.start));
        (a, b) = (edit.old.end, edit.new.end);
    }
    Ok(kept)
}

/// Report byte ranges, always at character boundaries, in two display lines.
pub(crate) fn words(old: &str, new: &str) -> Result<Vec<Hunk>, EditRefusal> {
    let (a, a_offsets) = tokens(old);
    let (b, b_offsets) = tokens(new);
    Ok(hunks(&a, &b)?
        .into_iter()
        .filter_map(|hunk| {
            let a = a_offsets[hunk.old.start]..a_offsets[hunk.old.end];
            let b = b_offsets[hunk.new.start]..b_offsets[hunk.new.end];
            let (prefix, suffix) = common_chars(&old[a.clone()], &new[b.clone()]);
            let old = a.start + prefix..a.end - suffix;
            let new = b.start + prefix..b.end - suffix;
            (!old.is_empty() || !new.is_empty()).then_some(Hunk { old, new })
        })
        .collect())
}

fn common_chars(old: &str, new: &str) -> (usize, usize) {
    let prefix = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    let suffix = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    (prefix, suffix)
}

fn tokens(text: &str) -> (Vec<&str>, Vec<usize>) {
    let mut offsets = Vec::new();
    let mut previous = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let kind = if text[at..].starts_with("<br>") {
            chars.next();
            chars.next();
            chars.next();
            3
        } else if ch == '\t' {
            3
        } else if ch.is_alphanumeric() || ch == '_' {
            1
        } else if ch.is_whitespace() {
            2
        } else {
            3
        };
        if kind == 3 || previous != kind {
            offsets.push(at);
        }
        previous = kind;
    }
    offsets.push(text.len());
    let tokens = offsets
        .windows(2)
        .map(|pair| &text[pair[0]..pair[1]])
        .collect();
    (tokens, offsets)
}

fn hunks(old: &[&str], new: &[&str]) -> Result<Vec<Hunk>, EditRefusal> {
    let first = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[first..]
        .iter()
        .rev()
        .zip(new[first..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let a = &old[first..old.len() - tail];
    let b = &new[first..new.len() - tail];
    let mut out = Vec::new();
    if a.is_empty() || b.is_empty() {
        if !(a.is_empty() && b.is_empty()) {
            out.push(Hunk {
                old: first..first + a.len(),
                new: first..first + b.len(),
            });
        }
        return Ok(out);
    }
    // Intern each token once so long or repeated strings don't multiply the
    // cost of the alignment. Refuse an enormous dense edit instead of pairing
    // unrelated paragraphs merely because the alignment exhausted its budget.
    let stride = b.len() + 1;
    const MAX_CELLS: usize = 4_000_000;
    let cells = (a.len() + 1)
        .checked_mul(stride)
        .filter(|n| *n <= MAX_CELLS)
        .ok_or(EditRefusal::Limit)?;
    let mut ids = std::collections::HashMap::new();
    let mut intern = |text| {
        let n = ids.len();
        *ids.entry(text).or_insert(n)
    };
    let a: Vec<_> = a.iter().copied().map(&mut intern).collect();
    let b: Vec<_> = b.iter().copied().map(&mut intern).collect();
    let mut lcs = vec![0_u32; cells];
    for (x, left) in a.iter().enumerate().rev() {
        for (y, right) in b.iter().enumerate().rev() {
            let i = x * stride + y;
            lcs[i] = if left == right {
                1 + lcs[i + stride + 1]
            } else {
                lcs[i + stride].max(lcs[i + 1])
            };
        }
    }
    let (mut x, mut y, mut start_x, mut start_y) = (0, 0, 0, 0);
    let mut add = |from_x, to_x, from_y, to_y| {
        if from_x != to_x || from_y != to_y {
            out.push(Hunk {
                old: first + from_x..first + to_x,
                new: first + from_y..first + to_y,
            });
        }
    };
    while x < a.len() && y < b.len() {
        let i = x * stride + y;
        if a[x] == b[y] {
            add(start_x, x, start_y, y);
            x += 1;
            y += 1;
            (start_x, start_y) = (x, y);
        } else if lcs[i + stride] >= lcs[i + 1] {
            x += 1;
        } else {
            y += 1;
        }
    }
    add(start_x, a.len(), start_y, b.len());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_lines_are_grouped_between_unchanged_anchors() {
        let old = ["first", "second", "anchor", "old"];
        let new = ["new first", "new second", "extra", "anchor", "new"];
        assert_eq!(
            lines(&old, &new).unwrap(),
            [
                Hunk {
                    old: 0..2,
                    new: 0..3
                },
                Hunk {
                    old: 3..4,
                    new: 4..5
                }
            ]
        );
    }

    #[test]
    fn word_diff_keeps_equal_words_and_unicode_boundaries() {
        assert_eq!(
            words("é two June", "ö two July").unwrap(),
            [
                Hunk {
                    old: 0..2,
                    new: 0..2
                },
                Hunk {
                    old: 9..11,
                    new: 9..11
                }
            ]
        );
    }
}
