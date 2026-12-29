use std::panic::{catch_unwind, AssertUnwindSafe};
pub use vt100::Screen as ParsedScreen;

const FALLBACK_TAIL_BYTES: usize = 16 * 1024;

pub fn render_screen(raw: &[u8], rows: u16, cols: u16) -> String {
    catch_unwind(AssertUnwindSafe(|| render_screen_inner(raw, rows, cols)))
        .unwrap_or_else(|_| render_raw_fallback(raw))
}

fn render_screen_inner(raw: &[u8], rows: u16, cols: u16) -> String {
    let mut parser = vt100::Parser::new(rows, cols, 0);
    parser.process(raw);
    render_parsed_screen(parser.screen(), rows, cols)
}

/// The text of `screen`, a terminal of `rows` by `cols`, as [`render_screen`]
/// shows it: one line per row with trailing blanks and blank last rows
/// removed.
pub fn render_parsed_screen(screen: &vt100::Screen, rows: u16, cols: u16) -> String {
    screen_lines(screen, rows, cols).join("\n")
}

fn screen_lines(screen: &vt100::Screen, rows: u16, cols: u16) -> Vec<String> {
    let mut lines: Vec<_> = (0..rows)
        .map(|row| screen_line(screen, row, cols).trim_end().to_owned())
        .collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

fn screen_line(screen: &vt100::Screen, row: u16, cols: u16) -> String {
    let mut text = String::new();
    for col in 0..cols {
        let cell = screen.cell(row, col);
        // A wide glyph already occupies its continuation column.
        if cell.is_some_and(vt100::Cell::is_wide_continuation) {
            continue;
        }
        let c = cell.map(|cell| cell.contents()).unwrap_or_default();
        if c.is_empty() {
            text.push(' ');
        } else {
            text.push_str(c);
        }
    }
    text
}

/// A wrapped group is one logical line. Keep its original row breaks when
/// projection does not change it, but never project separate pieces of a word.
pub fn render_projected_screen(
    screen: &mut ParsedScreen,
    rows: u16,
    cols: u16,
    project: impl Fn(&str) -> String,
) -> String {
    screen.set_scrollback(1);
    let starts_mid_line = screen.scrollback() != 0 && screen.row_wrapped(0);
    screen.set_scrollback(0);
    let rows = screen_lines(screen, rows, cols);
    // The top of a screen can be a continuation of a line that has scrolled
    // out of view. Its visible suffix alone cannot establish what it contains.
    let first = if starts_mid_line {
        (0..rows.len())
            .find(|row| !screen.row_wrapped(*row as u16))
            .map_or(rows.len(), |row| row + 1)
    } else {
        0
    };
    let mut logical = String::new();
    for (row, line) in rows.iter().enumerate().skip(first) {
        if row + 1 < rows.len() && screen.row_wrapped(row as u16) {
            // A printed space at the wrap is part of the logical line, even
            // though trailing spaces are trimmed in the displayed screen.
            logical.push_str(&screen_line(screen, row as u16, cols));
        } else {
            logical.push_str(line);
            if row + 1 < rows.len() {
                logical.push('\n');
            }
        }
    }
    let projected = project(&logical);
    let visible = if logical == projected {
        rows[first..].join("\n")
    } else {
        projected
    };
    if first == 0 {
        visible
    } else {
        let bytes = rows[..first]
            .iter()
            .map(|line| line.len() + 1)
            .sum::<usize>();
        format!("...<truncated {bytes} bytes>...\n{visible}")
    }
}

pub fn render_raw_fallback(raw: &[u8]) -> String {
    render_raw_tail_fallback(raw, raw.len())
}

/// [`render_raw_fallback`] for a capture of `total` bytes when only its
/// last bytes, `tail`, were read.
pub fn render_raw_tail_fallback(tail: &[u8], total: usize) -> String {
    let tail = &tail[crate::text_boundary::preserve_token_boundaries(
        tail,
        tail.len().saturating_sub(FALLBACK_TAIL_BYTES)..tail.len(),
        FALLBACK_TAIL_BYTES,
    )];
    let note = if total > FALLBACK_TAIL_BYTES {
        format!(
            "[PTY screen render panicked; showing last {} raw bytes]\n",
            tail.len()
        )
    } else {
        "[PTY screen render panicked; showing raw PTY bytes]\n".to_string()
    };
    format!("{note}{}", String::from_utf8_lossy(tail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_boundaries_protect_the_raw_pty_fallback() {
        let token = "Az-012345_6789+/=BCDef";
        let tail = " ".repeat(FALLBACK_TAIL_BYTES - 15) + " done";
        let raw = format!("{} {token}{tail}", " ".repeat(FALLBACK_TAIL_BYTES));
        let shown = render_raw_fallback(raw.as_bytes());
        assert_eq!(shown.split_once('\n').unwrap().1, tail);
    }

    #[test]
    fn wide_glyphs_do_not_insert_spaces_before_following_text() {
        assert_eq!(render_screen("界a 😀b".as_bytes(), 2, 20), "界a 😀b");
        assert_eq!(render_screen("界\x1b[2Cx".as_bytes(), 2, 20), "界  x");
    }

    const CASES: &[(&str, &[u8], &str)] = &[
        (
            "cap1_ls",
            include_bytes!("../../aft/tests/fixtures/pty_render/cap1_ls.raw"),
            include_str!("../../aft/tests/fixtures/pty_render/cap1_ls.xterm.txt"),
        ),
        (
            "cap2_sgr",
            include_bytes!("../../aft/tests/fixtures/pty_render/cap2_sgr.raw"),
            include_str!("../../aft/tests/fixtures/pty_render/cap2_sgr.xterm.txt"),
        ),
        (
            "cap3_box",
            include_bytes!("../../aft/tests/fixtures/pty_render/cap3_box.raw"),
            include_str!("../../aft/tests/fixtures/pty_render/cap3_box.xterm.txt"),
        ),
        (
            "cap4_cr",
            include_bytes!("../../aft/tests/fixtures/pty_render/cap4_cr.raw"),
            include_str!("../../aft/tests/fixtures/pty_render/cap4_cr.xterm.txt"),
        ),
        (
            "cap5_alt",
            include_bytes!("../../aft/tests/fixtures/pty_render/cap5_alt.raw"),
            include_str!("../../aft/tests/fixtures/pty_render/cap5_alt.xterm.txt"),
        ),
        (
            "cap6_vim",
            include_bytes!("../../aft/tests/fixtures/pty_render/cap6_vim.raw"),
            include_str!("../../aft/tests/fixtures/pty_render/cap6_vim.xterm.txt"),
        ),
    ];

    #[test]
    fn matches_xterm_headless_golden_corpus() {
        for (name, raw, expected) in CASES {
            assert_eq!(render_screen(raw, 24, 80), *expected, "{name}");
        }
    }

    #[test]
    fn panic_fallback_returns_raw_tail() {
        let raw = b"before panic";
        let rendered = catch_unwind(AssertUnwindSafe(|| {
            render_screen_catching(raw, || panic!("forced vt100 panic"))
        }))
        .expect("render_screen must catch renderer panics");
        assert!(rendered.starts_with("[PTY screen render panicked; showing raw PTY bytes]\n"));
        assert!(rendered.ends_with("before panic"));
    }

    #[test]
    fn fallback_trims_large_raw_payload_to_tail() {
        let raw = vec![b'x'; FALLBACK_TAIL_BYTES + 10];
        let rendered = render_raw_fallback(&raw);
        assert!(rendered.starts_with(&format!(
            "[PTY screen render panicked; showing last {FALLBACK_TAIL_BYTES} raw bytes]\n"
        )));
        assert_eq!(
            rendered.len(),
            format!("[PTY screen render panicked; showing last {FALLBACK_TAIL_BYTES} raw bytes]\n")
                .len()
                + FALLBACK_TAIL_BYTES
        );
    }

    fn render_screen_catching(raw: &[u8], render: impl FnOnce() -> String) -> String {
        catch_unwind(AssertUnwindSafe(render)).unwrap_or_else(|_| render_raw_fallback(raw))
    }
}
