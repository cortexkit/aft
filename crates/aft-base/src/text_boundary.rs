//! UTF-8 and token boundaries for slicing text.

use std::ops::Range;

pub fn floor_char_boundary(input: &str, mut index: usize) -> usize {
    while index > 0 && !input.is_char_boundary(index) {
        index -= 1;
    }
    index
}

pub fn ceil_char_boundary(input: &str, mut index: usize) -> usize {
    while index < input.len() && !input.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Whether a key can contain this byte.
pub fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'/' | b'=' | b'-')
}

/// Shrink a display window rather than expose a fragment of a key-shaped run.
/// The caller supplies the original, UTF-8-safe byte range and its capacity
/// (in bytes for byte limits, or characters for character limits). These runs
/// are ASCII, so their size can be compared with either kind of limit.
pub fn preserve_token_boundaries(
    input: &[u8],
    window: Range<usize>,
    capacity: usize,
) -> Range<usize> {
    fn crossing_run(input: &[u8], cut: usize, capacity: usize) -> Option<Range<usize>> {
        if cut == 0
            || cut >= input.len()
            || !is_token_byte(input[cut - 1])
            || !is_token_byte(input[cut])
        {
            return None;
        }

        // Stop once the run cannot fit. This also bounds the work for pages
        // of a large base64 blob that we have to cut inside anyway.
        let left = input[..cut]
            .iter()
            .rev()
            .take(capacity)
            .take_while(|&&byte| is_token_byte(byte))
            .count();
        if left == capacity {
            return None;
        }
        let remaining = capacity - left;
        let right = input[cut..]
            .iter()
            .take(remaining.saturating_add(1))
            .take_while(|&&byte| is_token_byte(byte))
            .count();
        (16..=capacity)
            .contains(&(left + right))
            .then_some(cut - left..cut + right)
    }

    if window.is_empty() || capacity < 16 {
        return window;
    }
    let start = crossing_run(input, window.start, capacity)
        .map_or(window.start, |run| run.end.min(window.end));
    let end =
        crossing_run(input, window.end, capacity).map_or(window.end, |run| run.start.max(start));
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_boundaries_shrink_either_or_both_ends() {
        let text = "é Ab9_.+/=-0123456 keep Ab9_.+/=-0123456 é";
        assert_eq!(preserve_token_boundaries(text.as_bytes(), 0..11, 16), 0..3);
        assert_eq!(
            preserve_token_boundaries(text.as_bytes(), 11..text.len(), 32),
            19..text.len()
        );
        assert_eq!(
            &text[preserve_token_boundaries(text.as_bytes(), 11..33, 22)],
            " keep "
        );
        assert_eq!(preserve_token_boundaries(text.as_bytes(), 3..19, 16), 3..19);
    }

    #[test]
    fn token_boundaries_leave_short_and_overwide_runs_alone() {
        let short = b" Ab9_.+/=-012345 ";
        assert_eq!(preserve_token_boundaries(short, 0..11, 32), 0..11);
        let long = b" Ab9_.+/=-0123456789 ";
        assert_eq!(preserve_token_boundaries(long, 0..17, 17), 0..17);
        assert_eq!(preserve_token_boundaries(long, 3..20, 17), 3..20);
    }
}
