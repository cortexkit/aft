//! Text operations shared by output compression, redaction and line counting.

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

/// Recognizes the compressor's omitted-lines marker so counters do not count
/// it as one of the lines shown.
pub fn is_omitted_lines_marker(line: &str) -> bool {
    let Some(rest) = line
        .trim()
        .strip_prefix("... ")
        .and_then(|rest| rest.strip_suffix(" omitted ..."))
    else {
        return false;
    };
    let Some((count, noun)) = rest.split_once(' ') else {
        return false;
    };
    !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()) && !noun.trim().is_empty()
}
