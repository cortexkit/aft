//! OpenCode edit cards use a different diff from the one produced for patch.
//! In particular, they retain CR and a trailing empty line and choose the
//! insertion first when backtracking an LCS tie in forward output order.

use std::fmt::Write as _;

const LCS_CELLS: usize = 25_010_001;
const MYERS_TRACE_CELLS: usize = 1_500_000;
const MYERS_WORK: usize = 25_000_000;
pub(super) const EQUAL: u8 = 2;
pub(super) const DELETE: u8 = 0;
pub(super) const INSERT: u8 = 1;

pub(super) fn unified(path: &str, before: &str, after: &str) -> String {
    let a: Vec<_> = before.split('\n').collect();
    let b: Vec<_> = after.split('\n').collect();
    let Some(steps) = changes(&a, &b) else {
        return format!(
            "Index: {path}\n(diff skipped: changed region exceeds the diff-work budget)\n"
        );
    };
    let mut out = format!("Index: {path}\n===================================================================\n--- {path}\n+++ {path}\n");
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (i, &step) in steps.iter().enumerate() {
        if step == EQUAL {
            continue;
        }
        let start = i.saturating_sub(3);
        let end = (i + 4).min(steps.len());
        // The plugin adds six to the inclusive end after applying context.
        if let Some(last) = ranges.last_mut().filter(|last| start < last.1 + 6) {
            last.1 = end;
        } else {
            ranges.push((start, end));
        }
    }
    let (mut old, mut new, mut cursor) = (0, 0, 0);
    for (start, end) in ranges {
        for &step in &steps[cursor..start] {
            old += usize::from(step != INSERT);
            new += usize::from(step != DELETE);
        }
        let hunk = &steps[start..end];
        let old_count = hunk.iter().filter(|&&s| s != INSERT).count();
        let new_count = hunk.iter().filter(|&&s| s != DELETE).count();
        let old_start = if old_count == 0 { 0 } else { old + 1 };
        let new_start = if new_count == 0 { 0 } else { new + 1 };
        let _ = writeln!(
            out,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for &step in hunk {
            let (prefix, line) = match step {
                INSERT => ('+', b[new]),
                DELETE => ('-', a[old]),
                _ => (' ', a[old]),
            };
            let _ = writeln!(out, "{prefix}{line}");
            old += usize::from(step != INSERT);
            new += usize::from(step != DELETE);
        }
        cursor = end;
    }
    out
}

fn changes(a: &[&str], b: &[&str]) -> Option<Vec<u8>> {
    let prefix = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];
    if (mid_a.len() + 1).saturating_mul(mid_b.len() + 1) <= LCS_CELLS {
        return Some(lcs(a, b, prefix, suffix));
    }
    let middle = myers(mid_a, mid_b)?;
    let mut result = Vec::with_capacity(prefix + middle.len() + suffix);
    result.resize(prefix, EQUAL);
    result.extend(middle);
    result.resize(result.len() + suffix, EQUAL);
    Some(result)
}

fn lcs(a: &[&str], b: &[&str], prefix: usize, suffix: usize) -> Vec<u8> {
    let n = a.len() - prefix - suffix;
    let m = b.len() - prefix - suffix;
    // Keep only the backtracking directions and two score rows, as the plugin
    // does, so even near the work budget the table stays small.
    let mut directions = vec![0u8; (n * m).div_ceil(4)];
    let mut previous = vec![0u16; m + 1];
    let mut current = vec![0u16; m + 1];
    for (i, old) in a[prefix..prefix + n].iter().enumerate() {
        for (j, new) in b[prefix..prefix + m].iter().enumerate() {
            let (score, step) = if old == new {
                (previous[j] + 1, EQUAL)
            } else if previous[j + 1] >= current[j] {
                (previous[j + 1], DELETE)
            } else {
                (current[j], INSERT)
            };
            current[j + 1] = score;
            let cell = i * m + j;
            directions[cell / 4] |= step << (cell % 4 * 2);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    let (mut i, mut j) = (a.len(), b.len());
    let mut result = Vec::with_capacity(i + j);
    while i != 0 && j != 0 {
        let step = if i > prefix && j > prefix && i <= prefix + n && j <= prefix + m {
            let cell = (i - prefix - 1) * m + j - prefix - 1;
            (directions[cell / 4] >> (cell % 4 * 2)) & 3
        } else if a[i - 1] == b[j - 1] {
            EQUAL
        } else if (i - 1).min(j) >= i.min(j - 1) {
            DELETE
        } else {
            INSERT
        };
        i -= usize::from(step != INSERT);
        j -= usize::from(step != DELETE);
        result.push(step);
    }
    result.resize(result.len() + i, DELETE);
    result.resize(result.len() + j, INSERT);
    result.reverse();
    result
}

pub(super) fn myers(a: &[&str], b: &[&str]) -> Option<Vec<u8>> {
    let prefix = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    if prefix == a.len().min(b.len()) {
        let mut steps = vec![EQUAL; prefix];
        steps.resize(
            a.len().max(b.len()),
            if a.len() > b.len() { DELETE } else { INSERT },
        );
        return Some(steps);
    }
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max_depth = (n + m).min(1_731);
    let offset = max_depth + 1;
    let at = |k| (offset + k) as usize;
    let mut frontier = vec![0isize; (2 * max_depth + 3) as usize];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut trace_cells = 0;
    let mut work = 0;
    for d in 0..=max_depth {
        for k in (-d..=d).step_by(2) {
            work += 1;
            if work > MYERS_WORK {
                return None;
            }
            let mut x = if k == -d || (k != d && frontier[at(k - 1)] < frontier[at(k + 1)]) {
                frontier[at(k + 1)]
            } else {
                frontier[at(k - 1)] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                work += 1;
                if work > MYERS_WORK {
                    return None;
                }
                x += 1;
                y += 1;
            }
            frontier[at(k)] = x;
            if x >= n && y >= m {
                return Some(backtrack(n, m, &trace));
            }
        }
        trace_cells += (d + 1) as usize;
        if trace_cells > MYERS_TRACE_CELLS {
            return None;
        }
        trace.push((-d..=d).step_by(2).map(|k| frontier[at(k)]).collect());
    }
    None
}

fn backtrack(mut x: isize, mut y: isize, trace: &[Vec<isize>]) -> Vec<u8> {
    let mut result = Vec::with_capacity((x + y) as usize);
    for (i, previous) in trace.iter().enumerate().rev() {
        let depth = i as isize + 1;
        let k = x - y;
        let at = |k| ((k + depth - 1) / 2) as usize;
        let insert = k == -depth || (k != depth && previous[at(k - 1)] < previous[at(k + 1)]);
        let previous_k = if insert { k + 1 } else { k - 1 };
        let previous_x = previous[at(previous_k)];
        let previous_y = previous_x - previous_k;
        while x > previous_x && y > previous_y {
            result.push(EQUAL);
            x -= 1;
            y -= 1;
        }
        if x == previous_x {
            result.push(INSERT);
            y -= 1;
        } else {
            result.push(DELETE);
            x -= 1;
        }
    }
    let equal = x.min(y);
    result.resize(result.len() + equal as usize, EQUAL);
    result.resize(result.len() + (x - equal) as usize, DELETE);
    result.resize(result.len() + (y - equal) as usize, INSERT);
    result.reverse();
    result
}
