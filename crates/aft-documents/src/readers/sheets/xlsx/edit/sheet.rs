use std::collections::{BTreeMap, HashMap};

use crate::package::{Node, Ns, Package, Span, Tree};
use crate::EditRefusal;

use super::book::Table;
use super::preview::range;
use super::xml::{attr, flag, one, span};
use super::{contains, point, Point, Rect, Result, DAMAGED, MAX_COL, MAX_ROW};

pub(super) struct Sheet {
    pub path: String,
    pub bytes: Vec<u8>,
    pub data: Span,
    pub root: Span,
    pub sheet_pr: Option<Span>,
    pub dimension: Option<(Span, Rect)>,
    pub rows: BTreeMap<u32, Row>,
    pub cells: BTreeMap<Point, Cell>,
    pub formulas: BTreeMap<Point, Formula>,
    pub special: Vec<(Rect, FormulaKind)>,
    pub merges: Vec<Rect>,
    pub tables: Vec<Table>,
    pub protected: bool,
    columns: Vec<(u32, u32, usize)>,
}

pub(super) struct Row {
    pub span: Span,
    pub style: Option<usize>,
    pub height: Vec<(&'static str, String)>,
}

pub(super) struct Cell {
    pub span: Span,
    pub style: Option<usize>,
    pub v: Option<Span>,
    pub inline: Option<Span>,
    pub formula: Option<Span>,
    pub string: Option<usize>,
    pub rich: Option<super::rich::Rich>,
    pub extra: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FormulaKind {
    Ordinary,
    Array,
    DataTable,
    SharedAnchor,
    SharedDerived,
}

pub(super) struct Formula {
    pub kind: FormulaKind,
    pub text: String,
    pub output: Rect,
}

impl Sheet {
    pub fn read(package: &mut Package<'_>, path: &str) -> Result<Self> {
        let bytes = package.part_bytes(path)?;
        let tree = package.position_part(&bytes)?;
        if !tree.is(Ns::Sheet, "worksheet") {
            return Err(DAMAGED);
        }
        let data = one(&tree, "sheetData")?.ok_or(DAMAGED)?;
        let mut sheet = Self {
            path: path.into(),
            root: span(&tree, &tree)?,
            data: span(&tree, data)?,
            sheet_pr: one(&tree, "sheetPr")?
                .map(|node| span(&tree, node))
                .transpose()?,
            dimension: one(&tree, "dimension")?
                .map(|node| {
                    Ok::<_, EditRefusal>((
                        span(&tree, node)?,
                        range(node.required(Ns::None, "ref")?).ok_or(DAMAGED)?,
                    ))
                })
                .transpose()?,
            rows: BTreeMap::new(),
            cells: BTreeMap::new(),
            formulas: BTreeMap::new(),
            merges: Vec::new(),
            tables: Vec::new(),
            special: Vec::new(),
            columns: Vec::new(),
            protected: one(&tree, "sheetProtection")?.is_some_and(|node| flag(node, "sheet")),
            bytes,
        };
        if let Some(merges) = one(&tree, "mergeCells")? {
            for entry in merges.children(Ns::Sheet, "mergeCell") {
                sheet
                    .merges
                    .push(range(entry.required(Ns::None, "ref")?).ok_or(DAMAGED)?);
            }
        }
        for col in tree
            .children(Ns::Sheet, "cols")
            .flat_map(|node| node.children(Ns::Sheet, "col"))
        {
            if let Some(style) = index(col, "style")? {
                let min = index(col, "min")?
                    .and_then(|n| n.checked_sub(1))
                    .filter(|&n| n <= MAX_COL as usize)
                    .ok_or(DAMAGED)? as u32;
                let max = index(col, "max")?
                    .and_then(|n| n.checked_sub(1))
                    .filter(|&n| n <= MAX_COL as usize && n >= min as usize)
                    .ok_or(DAMAGED)? as u32;
                sheet.columns.push((min, max, style));
            }
        }
        if let Some(parts) = one(&tree, "tableParts")? {
            let rels = package.relationships(path)?;
            for part in parts.children(Ns::Sheet, "tablePart") {
                let part = rels.entry(part.required(Ns::Rel, "id")?, "table")?;
                sheet.tables.push(Table::read(package, part)?);
            }
        }
        sheet.load_cells(&tree, data)?;
        Ok(sheet)
    }

    fn load_cells(&mut self, tree: &Tree, data: &Node) -> Result<()> {
        let mut next_row = 0;
        let mut shared = HashMap::new();
        let mut derived = Vec::new();
        for row in data.children(Ns::Sheet, "row") {
            let r = index(row, "r")?
                .map(|r| r.checked_sub(1).ok_or(DAMAGED))
                .transpose()?
                .unwrap_or(next_row as usize);
            if r < next_row as usize || r > MAX_ROW as usize {
                return Err(DAMAGED);
            }
            let r = r as u32;
            next_row = r + 1;
            let height = ["ht", "customHeight", "thickTop", "thickBot", "customFormat"]
                .into_iter()
                .filter_map(|key| attr(row, key).map(|value| (key, value.to_owned())))
                .collect();
            self.rows.insert(
                r,
                Row {
                    span: span(tree, row)?,
                    style: index(row, "s")?,
                    height,
                },
            );
            let mut next_col = 0;
            for cell in row.children(Ns::Sheet, "c") {
                let pos = attr(cell, "r")
                    .map(|r| point(r).ok_or(DAMAGED))
                    .transpose()?
                    .unwrap_or((r, next_col));
                if pos.0 != r || pos.1 < next_col || pos.1 > MAX_COL {
                    return Err(DAMAGED);
                }
                next_col = pos.1 + 1;
                let formula = one(cell, "f")?;
                let v = one(cell, "v")?;
                let inline = one(cell, "is")?;
                let string = if attr(cell, "t") == Some("s") {
                    v.map(|value| value.text().parse::<usize>().map_err(|_| DAMAGED))
                        .transpose()?
                } else {
                    None
                };
                self.cells.insert(
                    pos,
                    Cell {
                        span: span(tree, cell)?,
                        style: index(cell, "s")?,
                        v: v.map(|v| span(tree, v)).transpose()?,
                        inline: inline.map(|node| span(tree, node)).transpose()?,
                        rich: inline
                            .map(|node| super::rich::Rich::parse(tree, node, &self.bytes))
                            .transpose()?
                            .flatten(),
                        formula: formula.map(|node| span(tree, node)).transpose()?,
                        string,
                        extra: attr(cell, "cm").is_some()
                            || attr(cell, "vm").is_some()
                            || cell.elements().any(|node| {
                                node.ns != Ns::Sheet
                                    || !matches!(node.name.as_str(), "f" | "v" | "is")
                            }),
                    },
                );
                if let Some(formula) = formula {
                    let text = formula.text();
                    let reference = attr(formula, "ref")
                        .map(|value| range(value).ok_or(DAMAGED))
                        .transpose()?;
                    let (kind, output) = match attr(formula, "t") {
                        None | Some("normal") => (FormulaKind::Ordinary, (pos, pos)),
                        Some("array" | "dataTable") => {
                            let kind = if attr(formula, "t") == Some("array") {
                                FormulaKind::Array
                            } else {
                                FormulaKind::DataTable
                            };
                            let rect = reference.ok_or(DAMAGED)?;
                            if rect.0 != pos {
                                return Err(DAMAGED);
                            }
                            self.special.push((rect, kind));
                            (kind, rect)
                        }
                        Some("shared") => {
                            let id = index(formula, "si")?.ok_or(DAMAGED)?;
                            if let Some(rect) = reference {
                                if rect.0 != pos
                                    || text.is_empty()
                                    || shared.insert(id, (pos, text.clone(), rect)).is_some()
                                {
                                    return Err(DAMAGED);
                                }
                                (FormulaKind::SharedAnchor, (pos, pos))
                            } else {
                                derived.push((pos, id));
                                (FormulaKind::SharedDerived, (pos, pos))
                            }
                        }
                        _ => return Err(EditRefusal::UnsupportedStructure),
                    };
                    self.formulas.insert(pos, Formula { kind, text, output });
                }
            }
        }
        for (pos, id) in derived {
            let (origin, text, range) = shared.get(&id).ok_or(DAMAGED)?;
            if !contains(*range, pos) || *origin >= pos {
                return Err(DAMAGED);
            }
            self.formulas.get_mut(&pos).ok_or(DAMAGED)?.text =
                calamine::expand_shared_formula(text, *origin, pos).map_err(|_| DAMAGED)?;
        }
        Ok(())
    }

    pub fn style(&self, pos: Point, from_row: u32) -> Option<usize> {
        self.cells
            .get(&(from_row, pos.1))
            .and_then(|cell| cell.style)
            .or_else(|| self.rows.get(&from_row).and_then(|row| row.style))
            .or_else(|| {
                self.columns
                    .iter()
                    .rev()
                    .find(|&&(min, max, _)| (min..=max).contains(&pos.1))
                    .map(|&(_, _, style)| style)
            })
    }

    pub fn editable(&self, pos: Point, unlocked: bool) -> Result<()> {
        for &(range, kind) in &self.special {
            if contains(range, pos) {
                return Err(if kind == FormulaKind::Array {
                    EditRefusal::ArrayFormula
                } else {
                    EditRefusal::DataTable
                });
            }
        }
        if self
            .formulas
            .get(&pos)
            .is_some_and(|formula| formula.kind == FormulaKind::SharedAnchor)
        {
            return Err(EditRefusal::SharedFormulaAnchor);
        }
        if self
            .tables
            .iter()
            .any(|table| contains(table.rect, pos) && pos.0 - table.rect.0 .0 < table.header)
        {
            return Err(EditRefusal::SheetTableHeader);
        }
        if self
            .merges
            .iter()
            .any(|&range| contains(range, pos) && range.0 != pos)
        {
            return Err(EditRefusal::MergedCell);
        }
        if self.protected && !unlocked {
            return Err(EditRefusal::LockedCell);
        }
        if self.cells.get(&pos).is_some_and(|cell| cell.extra) {
            return Err(EditRefusal::UnsupportedStructure);
        }
        Ok(())
    }
}

fn index(node: &Node, name: &str) -> Result<Option<usize>> {
    attr(node, name)
        .map(|id| id.parse().map_err(|_| DAMAGED))
        .transpose()
}
