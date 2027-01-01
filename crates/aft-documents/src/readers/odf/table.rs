use super::paragraph;
use super::render::{text_group, Render};
use crate::package::{Line, Node, Ns, Result};
use crate::DocumentError;

const MAX_COLUMNS: u64 = 16_384;

impl<'a> Render<'a, '_> {
    pub(super) fn table(&mut self, table: &'a Node) -> Result<()> {
        self.out.space();
        let mut first = true;
        self.rows(table, &mut first)?;
        self.out.space();
        Ok(())
    }

    fn rows(&mut self, group: &'a Node, first: &mut bool) -> Result<()> {
        for node in group.elements() {
            if self.out.is_full() {
                break;
            }
            if row_group(node) {
                self.rows(node, first)?;
            } else if node.is(Ns::OdfTable, "table-row") {
                let mut line = Line::new(self.out.remaining());
                line.push("|");
                let columns = self.row(node, &mut line, false)?;
                for _ in 0..repeat(node, "number-rows-repeated") {
                    if !line.emit(self.out) {
                        break;
                    }
                    if *first {
                        *first = false;
                        let mut separator = Line::new(self.out.remaining());
                        separator.push("|");
                        for _ in 0..columns {
                            separator.push(" --- |");
                            if separator.is_cut() {
                                break;
                            }
                        }
                        separator.emit(self.out);
                    }
                }
            }
        }
        Ok(())
    }

    fn row(&mut self, row: &'a Node, line: &mut Line, nested: bool) -> Result<u64> {
        let mut columns = 0;
        let mut covered = 0;
        for node in row.elements() {
            if line.is_cut() {
                break;
            }
            let continuation = node.is(Ns::OdfTable, "covered-table-cell");
            if !continuation && !node.is(Ns::OdfTable, "table-cell") {
                continue;
            }
            let count = repeat(node, "number-columns-repeated");
            let span = if continuation {
                1
            } else {
                repeat(node, "number-columns-spanned")
            };
            if count > MAX_COLUMNS || span > MAX_COLUMNS {
                return Err(column_limit());
            }
            let mut cell = Line::new(line.remaining());
            if !continuation {
                self.blocks_in_line(node, &mut cell)?;
            }
            for _ in 0..count {
                if line.is_cut() {
                    break;
                }
                if continuation {
                    covered = u64::saturating_sub(covered, 1);
                } else {
                    // A span owns its columns even if the producer omitted the
                    // horizontal covered-cell placeholders from the XML.
                    fill_covered(line, nested, &mut columns, covered)?;
                    covered = span - 1;
                }
                push_cell(line, nested, &mut columns, &cell)?;
            }
        }
        fill_covered(line, nested, &mut columns, covered)?;
        Ok(columns)
    }

    pub(super) fn blocks_in_line(&mut self, root: &'a Node, line: &mut Line) -> Result<()> {
        self.joined_blocks(root, line, &mut false)
    }

    fn joined_blocks(
        &mut self,
        root: &'a Node,
        line: &mut Line,
        previous: &mut bool,
    ) -> Result<()> {
        for child in root.elements() {
            if line.is_cut() {
                break;
            }
            self.joined_block(child, line, previous)?;
        }
        Ok(())
    }

    pub(super) fn joined_block(
        &mut self,
        child: &'a Node,
        line: &mut Line,
        previous: &mut bool,
    ) -> Result<()> {
        if paragraph(child) {
            self.paragraph_in_line(child, line, previous, None)?;
        } else if child.is(Ns::OdfTable, "table") {
            line.push(" [nested table: ");
            self.nested_rows(child, line, &mut true)?;
            line.push("]");
            *previous = true;
        } else if child.is(Ns::OdfText, "list") {
            self.list_in_line(child, line, previous)?;
        } else if child.ns == Ns::OdfText && text_group(&child.name) {
            self.joined_blocks(child, line, previous)?;
        } else if child.ns == Ns::OdfDraw || child.is(Ns::OdfOffice, "annotation") {
            self.inline_element(child, line)?;
        }
        Ok(())
    }

    pub(super) fn paragraph_in_line(
        &mut self,
        child: &'a Node,
        line: &mut Line,
        previous: &mut bool,
        prefix: Option<&Line>,
    ) -> Result<()> {
        if *previous {
            line.push("<br>");
        }
        *previous = true;
        if let Some(prefix) = prefix {
            line.append(prefix);
        }
        let mut text = Line::new(line.remaining());
        self.inline(child, &mut text)?;
        self.heading(child, &text, line);
        line.append(&text);
        Ok(())
    }

    fn nested_rows(&mut self, root: &'a Node, line: &mut Line, first: &mut bool) -> Result<()> {
        for child in root.elements() {
            if line.is_cut() {
                break;
            }
            if row_group(child) {
                self.nested_rows(child, line, first)?;
            } else if child.is(Ns::OdfTable, "table-row") {
                let mut row = Line::new(line.remaining());
                self.row(child, &mut row, true)?;
                for _ in 0..repeat(child, "number-rows-repeated") {
                    if !*first {
                        line.push("; ");
                    }
                    *first = false;
                    line.append(&row);
                    if line.is_cut() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

fn row_group(node: &Node) -> bool {
    node.ns == Ns::OdfTable
        && matches!(
            node.name.as_str(),
            "table-header-rows" | "table-rows" | "table-row-group"
        )
}

fn repeat(node: &Node, attr: &str) -> u64 {
    node.attr(Ns::OdfTable, attr)
        .and_then(|n| n.parse().ok())
        .unwrap_or(1)
        .max(1)
}

fn column_limit() -> DocumentError {
    DocumentError::ReaderEnded {
        what: "OpenDocument table column limit reached".into(),
    }
}

fn fill_covered(line: &mut Line, nested: bool, columns: &mut u64, covered: u64) -> Result<()> {
    let blank = Line::new(0);
    for _ in 0..covered {
        if line.is_cut() {
            break;
        }
        push_cell(line, nested, columns, &blank)?;
    }
    Ok(())
}

fn push_cell(line: &mut Line, nested: bool, columns: &mut u64, cell: &Line) -> Result<()> {
    if *columns == MAX_COLUMNS {
        return Err(column_limit());
    }
    if nested {
        if *columns != 0 {
            line.push(" / ");
        }
        line.append(cell);
    } else {
        line.push(" ");
        line.push_cell(cell);
        line.push(" |");
    }
    *columns += 1;
    Ok(())
}
