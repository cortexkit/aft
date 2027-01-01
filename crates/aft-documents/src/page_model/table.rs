use crate::readers::sheets::escape_cell;

const MAX_HTML: usize = 64 * 1024;
const MAX_ROWS: usize = 128;
const MAX_COLS: usize = 32;

#[derive(Debug)]
pub(super) struct Table(Vec<Vec<String>>);

impl Table {
    pub(super) fn cells(&self) -> impl Iterator<Item = &str> {
        self.0.iter().flatten().map(String::as_str)
    }

    pub(super) fn markdown(&self) -> String {
        let mut out = String::new();
        let width = self.0.iter().map(Vec::len).max().unwrap_or(0);
        for (index, row) in self.0.iter().enumerate() {
            out.push('|');
            for col in 0..width {
                // A model can write any character as an entity, also an escape.
                let cell: String = row
                    .get(col)
                    .map_or("", String::as_str)
                    .chars()
                    .filter(|ch| !ch.is_control() || ch.is_whitespace())
                    .collect();
                out.push(' ');
                escape_cell(cell.trim(), &mut out);
                out.push_str(" |");
            }
            out.push('\n');
            if index == 0 {
                out.push('|');
                for _ in 0..width {
                    out.push_str(" --- |");
                }
                out.push('\n');
            }
        }
        out
    }
}

enum Token<'a> {
    Text(&'a str),
    Open(&'a str, &'a str),
    Close(&'a str),
    Break,
}

fn token(input: &str) -> (Token<'_>, &str) {
    if let Some(after) = input.strip_prefix('<') {
        let (end, rest) = after.split_at(after.find(['<', '>']).unwrap_or(after.len()));
        // A second '<' belongs to the next token, not to an unfinished tag.
        if rest.starts_with('>') {
            let tail = &rest[1..];
            let name = end.strip_prefix('/').unwrap_or(end);
            let split = name
                .find(|ch: char| ch.is_whitespace() || ch == '/')
                .unwrap_or(name.len());
            let (kind, attrs) = name.split_at(split);
            if kind.eq_ignore_ascii_case("br")
                && !end.starts_with('/')
                && matches!(attrs.trim(), "" | "/")
            {
                return (Token::Break, tail);
            }
            if ["table", "tr", "td", "th"]
                .iter()
                .any(|tag| kind.eq_ignore_ascii_case(tag))
            {
                return if end.starts_with('/') && attrs.trim().is_empty() {
                    (Token::Close(kind), tail)
                } else if !end.starts_with('/') {
                    (Token::Open(kind, attrs), tail)
                } else {
                    (Token::Text(&input[..input.len() - tail.len()]), tail)
                };
            }
            return (Token::Text(&input[..input.len() - tail.len()]), tail);
        }
        return (Token::Text("<"), after);
    }
    let (text, rest) = input.split_at(input.find('<').unwrap_or(input.len()));
    (Token::Text(text), rest)
}

fn spans(mut attrs: &str) -> Option<(usize, usize)> {
    let (mut width, mut height) = (None, None);
    while !attrs.is_empty() {
        if !attrs.starts_with(char::is_whitespace) {
            return None;
        }
        attrs = attrs.trim_start();
        if attrs.is_empty() {
            break;
        }
        let split = attrs.find(|ch: char| !ch.is_ascii_alphabetic())?;
        let (name, rest) = attrs.split_at(split);
        attrs = rest.trim_start().strip_prefix('=')?.trim_start();
        let value;
        if let Some(quote @ ('\'' | '"')) = attrs.chars().next() {
            let (val, rest) = attrs[1..].split_once(quote)?;
            value = val;
            attrs = rest;
        } else {
            let end = attrs.find(char::is_whitespace).unwrap_or(attrs.len());
            (value, attrs) = attrs.split_at(end);
        }
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let number = value.parse::<usize>().ok()?;
        if name.eq_ignore_ascii_case("colspan")
            && (1..=MAX_COLS).contains(&number)
            && width.is_none()
        {
            width = Some(number);
        } else if name.eq_ignore_ascii_case("rowspan")
            && (1..=MAX_ROWS).contains(&number)
            && height.is_none()
        {
            height = Some(number);
        } else {
            return None;
        }
    }
    Some((width.unwrap_or(1), height.unwrap_or(1)))
}

fn entities(mut text: &str, out: &mut String) {
    while let Some((before, after)) = text.split_once('&') {
        out.push_str(before);
        let entity = after
            .get(..after.floor_char_boundary(after.len().min(12)))
            .and_then(|prefix| prefix.split_once(';'));
        let decoded = entity.and_then(|(name, _)| {
            let ch = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => '\u{a0}',
                "thinsp" => '\u{2009}',
                name => {
                    let digits = name.strip_prefix('#')?;
                    let value = if let Some(hex) = digits.strip_prefix(['x', 'X']) {
                        u32::from_str_radix(hex, 16).ok()?
                    } else {
                        digits.parse().ok()?
                    };
                    char::from_u32(value)?
                }
            };
            Some((ch, name.len() + 1))
        });
        if let Some((ch, consumed)) = decoded {
            out.push(ch);
            text = &after[consumed..];
        } else {
            out.push('&');
            text = after;
        }
    }
    out.push_str(text);
}

#[derive(Default)]
struct Grid {
    rows: Vec<Vec<Option<String>>>,
    row: usize,
    col: usize,
}

impl Grid {
    fn cell(&mut self, width: usize, height: usize) -> Option<(usize, usize)> {
        if let Some(row) = self.rows.get(self.row) {
            while row.get(self.col).is_some_and(Option::is_some) {
                self.col += 1;
            }
        }
        let right = self.col + width;
        let bottom = self.row + height;
        if right > MAX_COLS || bottom > MAX_ROWS {
            return None;
        }
        if self.rows.len() < bottom {
            self.rows.resize_with(bottom, Vec::new);
        }
        for row in &mut self.rows[self.row..bottom] {
            if row.len() < right {
                row.resize_with(right, || None);
            }
            for slot in &mut row[self.col..right] {
                if slot.is_some() {
                    return None;
                }
                *slot = Some(String::new());
            }
        }
        let origin = (self.row, self.col);
        self.col = right;
        Some(origin)
    }
}

enum Position<'a> {
    Before,
    Table,
    Row,
    Cell(&'a str, usize, usize),
    After,
}

/// Accept one explicitly closed table. Apart from line breaks, unfamiliar
/// tags inside a cell are literal text, not additional table structure.
pub(super) fn parse(mut input: &str) -> Option<Table> {
    if input.len() > MAX_HTML {
        return None;
    }
    let mut grid = Grid::default();
    let mut position = Position::Before;
    while !input.is_empty() {
        let (item, tail) = token(input);
        input = tail;
        position = match (position, item) {
            (Position::Before, Token::Open(tag, attrs))
                if tag.eq_ignore_ascii_case("table") && attrs.trim().is_empty() =>
            {
                Position::Table
            }
            (Position::Table, Token::Open(tag, attrs))
                if tag.eq_ignore_ascii_case("tr")
                    && attrs.trim().is_empty()
                    && grid.row < MAX_ROWS =>
            {
                Position::Row
            }
            (Position::Row, Token::Open(tag, attrs))
                if tag.eq_ignore_ascii_case("td") || tag.eq_ignore_ascii_case("th") =>
            {
                let (width, height) = spans(attrs)?;
                let (row, col) = grid.cell(width, height)?;
                Position::Cell(tag, row, col)
            }
            (Position::Cell(open, _, _), Token::Close(tag)) if tag.eq_ignore_ascii_case(open) => {
                Position::Row
            }
            (Position::Row, Token::Close(tag))
                if tag.eq_ignore_ascii_case("tr") && grid.rows.get(grid.row).is_some() =>
            {
                grid.row += 1;
                grid.col = 0;
                Position::Table
            }
            (Position::Table, Token::Close(tag))
                if tag.eq_ignore_ascii_case("table")
                    && grid.row > 0
                    && grid.row == grid.rows.len() =>
            {
                Position::After
            }
            (Position::Cell(tag, row, col), Token::Text(text)) => {
                entities(text, grid.rows[row][col].as_mut()?);
                Position::Cell(tag, row, col)
            }
            (Position::Cell(tag, row, col), Token::Break) => {
                grid.rows[row][col].as_mut()?.push('\n');
                Position::Cell(tag, row, col)
            }
            (old, Token::Text(text)) if text.trim().is_empty() => old,
            _ => return None,
        };
    }
    if !matches!(position, Position::After) {
        return None;
    }
    Some(Table(
        grid.rows
            .into_iter()
            .map(|row| row.into_iter().map(Option::unwrap_or_default).collect())
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_model_table_spans_and_markdown_escaping() {
        let table = parse(
            "<TABLE><TR><TH rowspan='2'>A|B\\C</TH><TH colspan=2>Price &amp; tax</TH></TR>\n\
             <TR><TD>10\r\n20</TD><TD>&lt;x&gt;</TD></TR></TABLE>",
        )
        .unwrap();
        assert_eq!(
            table.markdown(),
            "| A\\|B\\\\C | Price & tax |  |\n| --- | --- | --- |\n|  | 10  20 | <x> |\n"
        );
    }

    #[test]
    fn page_model_table_keeps_foreign_markup_as_text() {
        let table = parse(
            "<table><tr><td>INV_2026&amp;[&lt;note&gt;]<small>extra</small></td></tr></table>",
        )
        .unwrap();
        assert!(table
            .markdown()
            .contains("INV_2026&[<note>]<small>extra</small>"));
    }

    #[test]
    fn page_model_table_break_tags_are_spaces_only_inside_cells() {
        let table =
            parse("<table><tr><td>One<br>Two<br/>Three<BR />Four&#x1b;</td></tr></table>").unwrap();
        assert_eq!(table.markdown(), "| One Two Three Four |\n| --- |\n");
        assert!(parse("<table><br><tr><td>One</td></tr></table>").is_none());
    }

    #[test]
    fn page_model_table_rejects_malformed_and_oversized() {
        for html in [
            "<table><tr><td><table></table></td></tr></table>",
            "<table><tr><td>a</th></tr></table>",
            "<table><tr><td rowspan=2>a</td></tr></table>",
            "<table><tr><td colspan=9999999999991>a</td></tr></table>",
            "<table><tr><td colspan=0>a</td></tr></table>",
            "<table><tr><td>a</td><td rowspan=2>b</td></tr><tr><td colspan=2>c</td></tr></table>",
            "<table><tr><td onclick='evil'>a</td></tr></table>",
            "<table><tr></tr></table>",
            "<table><tr><td>a</td></tr></table><table></table>",
        ] {
            assert!(parse(html).is_none(), "{html}");
        }
        assert!(parse(&"<".repeat(MAX_HTML + 1)).is_none());
    }

    #[test]
    fn page_model_table_parser_fuzz_smoke() {
        let atoms = [
            "<table>",
            "</table>",
            "<tr>",
            "</tr>",
            "<td>",
            "</td>",
            "<th rowspan=2>",
            "<",
            ">",
            "&",
            "&#x202f;",
            "<br/>",
            "'",
            "ą𝕏",
            "\r\n",
            "\0",
            "442",
        ];
        let mut random = 401_u32;
        for case in 0..10_000 {
            let mut input = String::new();
            if case % 2 == 0 {
                input.push_str("<table><tr><td>");
            }
            for _ in 0..(case % 70) {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                input.push_str(atoms[(random >> 24) as usize % atoms.len()]);
            }
            if case % 2 == 0 {
                input.push_str("</td></tr></table>");
            }
            if let Some(table) = parse(&input) {
                let md = table.markdown();
                assert!(md.len() <= 6 * MAX_HTML + 4 * MAX_ROWS * MAX_COLS);
                assert_eq!(md.lines().count(), table.0.len() + 1);
            }
        }
    }
}
