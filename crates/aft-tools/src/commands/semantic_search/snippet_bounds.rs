//! Size bounds for the text `aft_search` prints.
//!
//! Search results carry display snippets read from the matched files. A
//! minified bundle or a captured JSON document can keep its whole content on a
//! single line, so printing "the matching line" of such a file used to print
//! hundreds of kilobytes for one hit. The bounds here are applied where the
//! text is produced, not by cutting a finished reply:
//! - every snippet line is cut to the grep tool's line limit, with the grep
//!   tool's truncation marker;
//! - when the match sits far into a long line, the kept part of the line is a
//!   window around the match, so the reader still sees why the file matched;
//! - one reply stops adding result text once it reaches the grep tool's page
//!   budget, and says so.

use std::borrow::Cow;
use std::ops::Range;
use std::{fs, io, path::Path};

use aft_base::text_boundary::preserve_token_boundaries;

use super::{bounded_snippet_lines_from, request_files, waits, SnippetLines, SnippetReadPlan};
use crate::commands::grep::{
    truncate_grep_line, GREP_LINE_TRUNCATED_MARKER, GREP_MAX_LINE_CHARS, GREP_MAX_OUTPUT_BYTES,
};

/// Longest snippet line, in characters, a search reply prints.
pub(crate) const SNIPPET_LINE_MAX_CHARS: usize = GREP_MAX_LINE_CHARS;

/// Byte budget for the result text of one search reply (paths, symbol headers
/// and snippets). Result text past the budget is not rendered.
pub(crate) const SEARCH_MAX_OUTPUT_BYTES: usize = GREP_MAX_OUTPUT_BYTES;

pub(super) fn read_bounded_snippet_lines(
    path: &Path,
    plan: SnippetReadPlan,
) -> io::Result<Option<SnippetLines>> {
    // Use existing request bytes instead of reopening the file.
    if let Some(file) = request_files::current().and_then(|files| files.kept(path)) {
        return Ok(bounded_snippet_lines_from(&mut file.bytes(), plan));
    }
    let _read = waits::time(waits::SearchWait::FileRead);
    aft_base::cloud_files::require_local(path)?;
    let file = aft_base::call_places::open(path)?;
    #[cfg(test)]
    crate::search_hot_path_measurements::record_file_read_path(path);
    #[cfg(test)]
    super::test_bridge::record_request_file_read(path);
    let size = file.metadata().map_or(0, |metadata| metadata.len());
    let mut reader = io::BufReader::new(CountedRead { file, read: 0 });
    let lines = bounded_snippet_lines_from(&mut reader, plan);
    crate::large_read::record(
        crate::large_read::Site::SnippetLines,
        size,
        reader.get_ref().read,
    );
    Ok(lines)
}

struct CountedRead {
    file: fs::File,
    read: u64,
}

impl io::Read for CountedRead {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = io::Read::read(&mut self.file, buffer)?;
        self.read += count as u64;
        Ok(count)
    }
}

pub(super) fn set_structured_snippet(row: &mut serde_json::Value, snippet: &str) {
    // A snippet can contain multiple display lines; leave room for their context.
    const STRUCTURED_SNIPPET_BYTES: usize = 16 * 1024;
    crate::tool_output::bounded_record_field(
        row,
        "snippet",
        "snippet",
        snippet,
        STRUCTURED_SNIPPET_BYTES,
    );
}

/// Appended to a snippet line that was cut before its end.
pub(crate) const SNIPPET_LINE_TRUNCATED_MARKER: &str = GREP_LINE_TRUNCATED_MARKER;

/// Printed in place of the text skipped before a window that starts mid-line.
const LEADING_ELLIPSIS: &str = "…";

/// Characters kept ahead of the match when a window starts mid-line, so the
/// match is shown with some of the text that leads into it.
const WINDOW_LEAD_CHARS: usize = 80;

#[derive(Clone)]
pub(crate) struct RenderedWindow {
    pub(crate) text: String,
    /// Zero-based character offset of the kept content in the original line.
    pub(crate) origin: usize,
    /// Byte range of the original content within `text`, excluding cut markers.
    pub(crate) content: std::ops::Range<usize>,
}

impl RenderedWindow {
    fn new(body: String, origin: usize, leading: &str, trailing: &str) -> Self {
        Self {
            content: leading.len()..leading.len() + body.len(),
            text: if leading.is_empty() && trailing.is_empty() {
                body
            } else {
                format!("{leading}{body}{trailing}")
            },
            origin,
        }
    }
}

/// Incremental equivalent of `window_snippet_line`, indexed by character
/// column. It keeps only the prefix, the match window and a bounded tail.
pub(crate) struct LineWindow {
    anchor: usize,
    match_bytes: usize,
    count: usize,
    window: String,
    tail: std::collections::VecDeque<char>,
    pending: Option<char>,
}

impl LineWindow {
    pub(crate) fn new(column: u32, match_bytes: usize) -> Self {
        Self {
            anchor: column.saturating_sub(1) as usize,
            match_bytes,
            count: 0,
            window: String::new(),
            tail: std::collections::VecDeque::new(),
            pending: None,
        }
    }

    pub(crate) fn push(&mut self, text: &str) {
        for character in text.chars() {
            if let Some(previous) = self.pending.replace(character) {
                self.character(previous);
            }
        }
    }

    fn character(&mut self, character: char) {
        let context = SNIPPET_LINE_MAX_CHARS;
        let start = self.start().saturating_sub(context);
        if (start..self.context_end()).contains(&self.count) {
            self.window.push(character);
        }
        if self.tail.len() == 2 * context {
            self.tail.pop_front();
        }
        self.tail.push_back(character);
        self.count += 1;
    }

    fn start(&self) -> usize {
        self.anchor.saturating_sub(WINDOW_LEAD_CHARS)
    }

    fn context_end(&self) -> usize {
        self.start()
            .saturating_add(self.body_chars() + SNIPPET_LINE_MAX_CHARS)
    }

    fn body_chars(&self) -> usize {
        SNIPPET_LINE_MAX_CHARS - usize::from(self.start() != 0)
    }

    /// Once the window has its trailing context, later bytes cannot change it.
    pub(crate) fn ready(&self) -> bool {
        self.count >= self.context_end()
    }

    pub(crate) fn finish(mut self) -> RenderedWindow {
        if let Some(last) = self.pending.take().filter(|&character| character != '\r') {
            self.character(last);
        }
        if self.count <= SNIPPET_LINE_MAX_CHARS {
            return RenderedWindow::new(self.tail.into_iter().collect(), 0, "", "");
        }
        let body = self.body_chars();
        let start = self.start().min(self.count - body);
        let end = start + body;
        let (context, origin) = if end == self.count {
            let origin = self.count - self.tail.len();
            (self.tail.into_iter().collect(), origin)
        } else {
            let origin = self.start().saturating_sub(SNIPPET_LINE_MAX_CHARS);
            (self.window, origin)
        };
        let anchor = char_byte(&context, self.anchor.saturating_sub(origin));
        render_window(
            &context,
            start..end,
            origin,
            self.count,
            anchor..anchor.saturating_add(self.match_bytes.max(1)),
        )
    }
}

/// Cut a snippet line to [`SNIPPET_LINE_MAX_CHARS`] characters from its start.
///
/// A line this module already cut (it ends with the truncation marker and is
/// within the limit before it) is returned unchanged, so applying the cap at
/// both the snippet source and the renderer never cuts a line twice.
pub(crate) fn cap_snippet_line(line: &str) -> Cow<'_, str> {
    // A line of at most SNIPPET_LINE_MAX_CHARS bytes cannot hold more
    // characters than that, so the common short line skips the char count.
    if line.len() <= SNIPPET_LINE_MAX_CHARS || is_already_bounded(line) {
        return Cow::Borrowed(line);
    }
    match truncate_grep_line(line) {
        (text, true) => Cow::Owned(text),
        (_, false) => Cow::Borrowed(line),
    }
}

/// Append each capped snippet line, recording only content admitted to the page.
pub(super) fn push_snippet_lines(out: &mut BudgetedText, rank: usize, snippet: &str) -> bool {
    super::entry::capture::render_snippet(rank, |mut captured| {
        snippet.lines().all(|line| {
            let line = cap_snippet_line(line);
            let accepted = out.push(&format!("\n      {line}"));
            if let Some(captured) = captured.as_deref_mut() {
                if accepted {
                    captured.push_line(&line);
                }
                if !accepted || matches!(line, Cow::Owned(_)) {
                    captured.mark_clipped();
                }
            }
            accepted
        })
    })
}

/// Owned variant of [`cap_snippet_line`] that reuses the line's allocation
/// when nothing is cut.
pub(crate) fn cap_owned_snippet_line(line: String) -> String {
    match cap_snippet_line(&line) {
        Cow::Borrowed(_) => line,
        Cow::Owned(capped) => capped,
    }
}

fn is_already_bounded(line: &str) -> bool {
    line.strip_suffix(SNIPPET_LINE_TRUNCATED_MARKER)
        .is_some_and(|kept| kept.chars().count() <= SNIPPET_LINE_MAX_CHARS)
}

/// Bound `line` to [`SNIPPET_LINE_MAX_CHARS`] characters while keeping the text
/// at byte offset `anchor` (the start of the match) visible.
///
/// A line within the limit is returned whole. A match near the start keeps the
/// start of the line. A match further in yields a window that starts a little
/// before the match, prefixed with an ellipsis and, when the line continues
/// past the window, followed by the truncation marker.
pub(crate) fn window_snippet_line(line: &str, anchor: usize) -> String {
    if line.len() <= SNIPPET_LINE_MAX_CHARS {
        return line.to_string();
    }
    let total_chars = line.chars().count();
    if total_chars <= SNIPPET_LINE_MAX_CHARS {
        return line.to_string();
    }
    let anchor = floor_char_boundary(line, anchor);
    let chars_before_anchor = line[..anchor].chars().count();
    if chars_before_anchor <= WINDOW_LEAD_CHARS && is_already_bounded(line) {
        return line.to_owned();
    }
    let body_chars = SNIPPET_LINE_MAX_CHARS - usize::from(chars_before_anchor > WINDOW_LEAD_CHARS);
    let start_char = chars_before_anchor
        .saturating_sub(WINDOW_LEAD_CHARS)
        .min(total_chars - body_chars);
    render_window(
        line,
        start_char..start_char + body_chars,
        0,
        total_chars,
        anchor..anchor.saturating_add(1),
    )
    .text
}

fn char_byte(line: &str, index: usize) -> usize {
    line.char_indices()
        .nth(index)
        .map_or(line.len(), |(byte, _)| byte)
}

fn render_window(
    context: &str,
    chars: Range<usize>,
    origin: usize,
    total_chars: usize,
    matched: Range<usize>,
) -> RenderedWindow {
    let original = char_byte(context, chars.start - origin)..char_byte(context, chars.end - origin);
    let safe = preserve_token_boundaries(context.as_bytes(), original.clone(), chars.len());
    let match_start = original.start.max(matched.start);
    let match_end = original.end.min(matched.end);
    let range = if match_start < match_end && (safe.start > match_start || safe.end < match_end) {
        original
    } else {
        safe
    };
    RenderedWindow::new(
        context[range.clone()].to_owned(),
        origin + context[..range.start].chars().count(),
        if chars.start == 0 {
            ""
        } else {
            LEADING_ELLIPSIS
        },
        if chars.end == total_chars {
            ""
        } else {
            SNIPPET_LINE_TRUNCATED_MARKER
        },
    )
}

/// Byte offset of the first case-insensitive (ASCII) occurrence of `needle`
/// in `line`, preferring an occurrence that stands as a whole word (not inside
/// a longer identifier) over one embedded in a longer word. `needle` must
/// already be lowercase.
pub(crate) fn find_ascii_case_insensitive(line: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    // ASCII lowercasing keeps every byte offset, so an offset found in the
    // lowered copy is valid in `line`.
    let lowered = line.to_ascii_lowercase();
    let bytes = lowered.as_bytes();
    let is_word_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut first = None;
    for (start, _) in lowered.match_indices(needle) {
        first.get_or_insert(start);
        let end = start + needle.len();
        let starts_word = start == 0 || !is_word_byte(bytes[start - 1]);
        let ends_word = end == bytes.len() || !is_word_byte(bytes[end]);
        if starts_word && ends_word {
            return Some(start);
        }
    }
    first
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
#[test]
fn token_boundaries_keep_search_snippets_and_grep_matches_whole() {
    let left = "Lt_01+/=aBcD-Ef2345";
    let right = "Rt_67+/=gHiJ-Kl8901";
    let start = 110;
    let end = start + SNIPPET_LINE_MAX_CHARS - 1;
    let mut line = " ".repeat(end + 200);
    line.replace_range(start - 9..start - 9 + left.len(), left);
    line.replace_range(end - 9..end - 9 + right.len(), right);
    let anchor = start + WINDOW_LEAD_CHARS;
    line.replace_range(anchor..anchor + 6, "needle");
    let snippet = window_snippet_line(&line, anchor);
    assert!(snippet.contains("needle"));
    assert!(snippet.ends_with(SNIPPET_LINE_TRUNCATED_MARKER));
    for token in [left, right] {
        assert!(token
            .as_bytes()
            .windows(8)
            .all(|piece| !snippet.as_bytes().windows(8).any(|shown| shown == piece)));
    }

    let mut window = LineWindow::new(anchor as u32 + 1, 6);
    window.push(&line[..end]);
    assert!(!window.ready());
    window.push(&line[end..]);
    let shown = window.finish();
    assert_eq!(shown.text, snippet);
    assert_eq!(shown.origin, start - 9 + left.len());

    // The right cut crosses a run containing the match. Keep the old window.
    let matched_run = format!("needle{}", "x".repeat(440));
    line.replace_range(anchor..anchor + matched_run.len(), &matched_run);
    let mut window = LineWindow::new(anchor as u32 + 1, 6);
    window.push(&line);
    let shown = window.finish();
    assert!(shown.text.contains("needle"));
    assert_eq!(shown.origin, start);
    assert!(shown.text.ends_with(SNIPPET_LINE_TRUNCATED_MARKER));
}

/// Result text under construction for one reply, bounded by a byte budget.
///
/// Pieces are appended in reading order. The first piece is always accepted
/// (a reply never comes back empty while results exist); after that, the first
/// piece that would pass the budget is refused, and so is every later piece,
/// so no text is rendered past the cut.
pub(crate) struct BudgetedText {
    text: String,
    max_bytes: usize,
    cut: bool,
}

impl BudgetedText {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            max_bytes,
            cut: false,
        }
    }

    /// Append `piece` and return true, or refuse it (and everything after it)
    /// and return false when it would pass the budget.
    pub(crate) fn push(&mut self, piece: &str) -> bool {
        if self.cut {
            return false;
        }
        if !self.text.is_empty() && self.text.len() + piece.len() > self.max_bytes {
            self.cut = true;
            return false;
        }
        self.text.push_str(piece);
        true
    }

    pub(crate) fn is_cut(&self) -> bool {
        self.cut
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(crate) fn into_string(self) -> String {
        self.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_lines_are_untouched() {
        assert_eq!(cap_snippet_line("fn main() {}"), "fn main() {}");
        assert_eq!(window_snippet_line("fn main() {}", 3), "fn main() {}");
    }

    #[test]
    fn structured_snippet_bounds_utf8_and_only_marks_cuts() {
        let mut row = serde_json::json!({"file": "example.rs", "start_line": 17});
        set_structured_snippet(&mut row, "let sample = 42;");
        assert_eq!(row["snippet"], "let sample = 42;");
        assert!(row.get("snippet_truncated").is_none());

        let snippet = format!("needle{}", "🦀".repeat(10_000));
        set_structured_snippet(&mut row, &snippet);
        let retained = row["snippet"].as_str().unwrap();
        assert!(retained.starts_with("needle"));
        assert!(retained.ends_with('…'));
        assert!(retained.len() < snippet.len());
        assert_eq!(row["snippet_original_bytes"], snippet.len());
        assert_eq!(row["snippet_truncated"], true);
        assert_eq!(row["file"], "example.rs");
        assert_eq!(row["start_line"], 17);
    }

    #[test]
    fn long_line_is_cut_at_the_grep_limit_with_the_grep_marker() {
        let line = "é".repeat(SNIPPET_LINE_MAX_CHARS + 50);
        let capped = cap_snippet_line(&line);
        assert_eq!(
            capped,
            format!(
                "{}{}",
                "é".repeat(SNIPPET_LINE_MAX_CHARS),
                SNIPPET_LINE_TRUNCATED_MARKER
            )
        );
        // Capping an already capped line changes nothing.
        assert_eq!(cap_snippet_line(&capped), capped);
    }

    #[test]
    fn window_keeps_a_match_deep_inside_a_long_line() {
        let line = format!("{}needle_here{}", "a".repeat(10_000), "b".repeat(10_000));
        let anchor = line.find("needle_here").unwrap();
        let window = window_snippet_line(&line, anchor);
        assert!(window.starts_with(LEADING_ELLIPSIS));
        assert!(window.ends_with(SNIPPET_LINE_TRUNCATED_MARKER));
        assert!(window.contains("needle_here"));
        let body = window.strip_suffix(SNIPPET_LINE_TRUNCATED_MARKER).unwrap();
        assert_eq!(body.chars().count(), SNIPPET_LINE_MAX_CHARS);
        assert_eq!(cap_snippet_line(&window), window);
    }

    #[test]
    fn window_near_the_end_of_a_line_stays_full_and_unmarked() {
        let line = format!("{}needle", "a".repeat(2_000));
        let window = window_snippet_line(&line, line.len() - "needle".len());
        assert!(window.starts_with(LEADING_ELLIPSIS));
        assert!(window.ends_with("needle"));
        assert_eq!(window.chars().count(), SNIPPET_LINE_MAX_CHARS);
    }

    #[test]
    fn window_with_an_early_match_keeps_the_line_start() {
        let line = format!("needle{}", "a".repeat(2_000));
        let window = window_snippet_line(&line, 0);
        assert!(window.starts_with("needle"));
        assert!(window.ends_with(SNIPPET_LINE_TRUNCATED_MARKER));
    }

    #[test]
    fn anchor_prefers_a_whole_word_occurrence() {
        assert_eq!(
            find_ascii_case_insensitive("prefix then Fix it", "fix"),
            Some(12)
        );
        assert_eq!(find_ascii_case_insensitive("prefix only", "fix"), Some(3));
        assert_eq!(find_ascii_case_insensitive("nothing", "fix"), None);
    }

    #[test]
    fn budget_accepts_the_first_piece_and_refuses_everything_after_the_cut() {
        let mut text = BudgetedText::new(10);
        assert!(text.push("0123456789abc"));
        assert!(!text.push("x"));
        assert!(text.is_cut());
        assert!(!text.push(""));
        assert_eq!(text.into_string(), "0123456789abc");
    }
}
