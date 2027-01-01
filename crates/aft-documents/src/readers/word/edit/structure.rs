use std::collections::{HashMap, HashSet};
use std::ops::Range;

use super::{
    content,
    revisions::{Names, Revisions},
    Result,
};
use crate::edit::xml::{escape, Patches};
use crate::package::{Node, Ns, Positions, Span};
use crate::readers::word::{styles::Styles, Block, W};
use crate::EditRefusal;

pub(super) enum Action<'a> {
    Remove,
    Insert {
        after: bool,
        display: &'a str,
        list: Option<&'a str>,
    },
    FillCell {
        column: usize,
        value: &'a str,
    },
}

pub(super) struct BlockEdit<'a> {
    pub span: Span,
    pub block: Block,
    pub action: Action<'a>,
}

pub(super) struct Tracking<'a> {
    pub names: &'a Names,
    pub revisions: &'a mut Revisions,
    pub paragraph_mark: ParagraphMark,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ParagraphMark {
    Insert,
    Inherited,
    None,
}

impl Tracking<'_> {
    pub(super) fn marked(&mut self, tag: &str, content: Option<&str>) -> Result<String> {
        self.revisions.mark(self.names, tag, content)
    }
}

pub(super) struct Location<'a> {
    pub node: &'a Node,
    pub parent: &'a Node,
    pub restriction: Option<EditRefusal>,
    pub alternate: Option<Span>,
    pub paragraph: Option<Span>,
    pub insertion: Option<&'a Node>,
    pub moved: bool,
}

pub(super) fn locations<'a>(
    root: &'a Node,
    positions: &Positions,
    targets: &HashSet<Span>,
) -> HashMap<Span, Location<'a>> {
    fn scan<'a>(
        node: &'a Node,
        positions: &Positions,
        targets: &HashSet<Span>,
        context: &Location<'a>,
        found: &mut HashMap<Span, Location<'a>>,
    ) {
        for child in node.elements() {
            let Location {
                ref restriction,
                mut alternate,
                mut paragraph,
                mut insertion,
                mut moved,
                ..
            } = *context;
            if child.is(Ns::Mc, "AlternateContent") {
                alternate = positions.get(child);
            }
            if child.is(W, "p") {
                paragraph = positions.get(child);
            }
            if child.is(W, "ins") {
                moved |= insertion.is_some();
                insertion = Some(child);
            }
            moved |= child.is(W, "moveTo");
            let restriction = restriction.clone().or_else(|| {
                if child.is(Ns::Mc, "AlternateContent") {
                    Some(EditRefusal::AlternateContent)
                } else if computed(child) {
                    Some(EditRefusal::Computed)
                } else {
                    None
                }
            });
            let location = Location {
                node: child,
                parent: node,
                restriction,
                alternate,
                paragraph,
                insertion,
                moved,
            };
            scan(child, positions, targets, &location, found);
            if let Some(span) = positions.get(child).filter(|span| targets.contains(span)) {
                found.insert(span, location);
            }
        }
    }
    let mut found = HashMap::new();
    scan(
        root,
        positions,
        targets,
        &Location {
            node: root,
            parent: root,
            restriction: None,
            alternate: None,
            paragraph: None,
            insertion: None,
            moved: false,
        },
        &mut found,
    );
    found
}

fn computed(node: &Node) -> bool {
    node.is(W, "fldSimple")
        || (node.is(W, "sdt")
            && node.child(W, "sdtPr").is_some_and(|p| {
                ["dataBinding", "docPartObj", "docPartList"]
                    .iter()
                    .any(|name| p.child(W, name).is_some())
            }))
}

pub(super) fn patch(
    xml: &str,
    positions: &Positions,
    location: &Location<'_>,
    edit: BlockEdit<'_>,
    styles: &Styles,
    patches: &mut Patches,
    tracking: Option<Tracking<'_>>,
) -> Result<()> {
    if let Some(reason) = &location.restriction {
        return Err(reason.clone());
    }
    let node = location.node;
    let parent = location.parent;
    let span = edit.span;
    match (edit.block, edit.action) {
        (Block::Paragraph, Action::Remove) => {
            removable(node)?;
            if parent.ns != W || !matches!(parent.name.as_str(), "body" | "hdr" | "ftr") {
                return Err(EditRefusal::UnsupportedStructure);
            }
            patches.replace(span.start as usize..span.end as usize, String::new());
        }
        (
            Block::Paragraph,
            Action::Insert {
                after,
                display,
                list,
            },
        ) => {
            if parent.ns != W || !matches!(parent.name.as_str(), "body" | "hdr" | "ftr") {
                return Err(EditRefusal::UnsupportedStructure);
            }
            let at = if after { span.end } else { span.start } as usize;
            let (display, heading) = heading(display);
            let display = match list {
                Some(mark) => display.strip_prefix(mark).ok_or(EditRefusal::ListMark)?,
                None => display,
            };
            patches.replace(
                at..at,
                paragraph(
                    xml,
                    positions,
                    node,
                    styles,
                    display,
                    heading,
                    list.is_some(),
                    tracking,
                )?,
            );
        }
        (
            Block::Row,
            Action::Insert {
                after: true,
                display,
                ..
            },
        ) if parent.is(W, "tbl") => {
            let at = span.end as usize;
            patches.replace(
                at..at,
                row(xml, positions, node, styles, display, tracking)?,
            );
        }
        (Block::Row, Action::FillCell { column, value }) => {
            fill_cell(xml, positions, node, column, value, patches, tracking)?
        }
        _ => return Err(EditRefusal::UnsupportedStructure),
    }
    Ok(())
}

/// Word calls a header or footer without any paragraph damaged. Its words can
/// still be cleared, which leaves an empty paragraph.
pub(super) fn keeps_a_paragraph(root: &Node, edits: &[BlockEdit<'_>]) -> Result<()> {
    let removed = edits
        .iter()
        .filter(|edit| matches!(edit.action, Action::Remove))
        .count();
    if removed > 0 && (root.is(W, "hdr") || root.is(W, "ftr")) {
        let blocks = root.elements().filter(|node| node.is(W, "p")).count();
        if blocks <= removed {
            return Err(EditRefusal::LastParagraph);
        }
    }
    Ok(())
}

pub(super) fn removable(node: &Node) -> Result<()> {
    for child in node.descendants() {
        if child.is(Ns::Mc, "AlternateContent") {
            return Err(EditRefusal::AlternateContent);
        }
        if computed(child) {
            return Err(EditRefusal::Computed);
        }
        if child.ns != W {
            continue;
        }
        match child.name.as_str() {
            "sectPr" => return Err(EditRefusal::SectionBreak),
            "br" if matches!(child.attr(W, "type"), Some("page" | "column")) => {
                return Err(EditRefusal::SectionBreak)
            }
            "drawing" | "pict" | "object" => return Err(EditRefusal::Picture),
            "footnoteReference" | "endnoteReference" => return Err(EditRefusal::NoteMark),
            "commentReference" => return Err(EditRefusal::Comment),
            "bookmarkStart" | "bookmarkEnd" | "commentRangeStart" | "commentRangeEnd"
            | "permStart" | "permEnd" | "moveFromRangeStart" | "moveFromRangeEnd"
            | "moveToRangeStart" | "moveToRangeEnd" => return Err(EditRefusal::RangeMarker),
            "fldChar" | "instrText" => return Err(EditRefusal::Computed),
            "ins" | "del" | "moveFrom" | "moveTo" => return Err(EditRefusal::UnsupportedStructure),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn heading(text: &str) -> (&str, Option<u8>) {
    let n = text.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&n) {
        if let Some(tail) = text[n..].strip_prefix(' ') {
            return (tail, Some(n as u8 - 1));
        }
    }
    (text, None)
}

#[allow(clippy::too_many_arguments)]
fn paragraph(
    xml: &str,
    positions: &Positions,
    template: &Node,
    styles: &Styles,
    value: &str,
    heading: Option<u8>,
    list: bool,
    mut tracking: Option<Tracking<'_>>,
) -> Result<String> {
    let prefix = prefix(xml, positions, template)?;
    let previous = styles.paragraph(template).0;
    let style_id = heading
        .map(|level| styles.heading_style(level).ok_or(EditRefusal::HeadingMark))
        .transpose()?;
    let keep_style = heading.is_none()
        && previous.outline.is_none_or(|level| level >= 9)
        && (list || previous.num.is_none_or(|num| num == 0));
    let mut result = format!("<{prefix}p>");
    let props = template.child(W, "pPr");
    let keep_final = tracking
        .as_ref()
        .is_some_and(|tracking| tracking.paragraph_mark == ParagraphMark::Inherited);
    let is_tracked = tracking.is_some();
    let mark = match tracking.as_mut() {
        Some(tracking) if tracking.paragraph_mark == ParagraphMark::Insert => {
            tracking.marked("ins", None)?
        }
        _ => String::new(),
    };
    if keep_final {
        // A rejecting editor retains the last physical mark. Its properties
        // must be the old last paragraph's properties as well as the new look.
        let same_style = match style_id {
            Some(id) => {
                props
                    .and_then(|props| props.child(W, "pStyle"))
                    .and_then(super::super::styles::val)
                    == Some(id)
            }
            None => keep_style,
        };
        if !same_style
            || props.is_some_and(|props| {
                props.elements().any(|child| {
                    child.is(W, "sectPr")
                        || revision_property(child)
                        || child.descendants().any(revision_property)
                })
            })
        {
            return Err(EditRefusal::TrackedLastInsert);
        }
        if let Some(props) = props {
            result.push_str(raw(xml, positions, props)?);
        }
    } else if props.is_some() || style_id.is_some() || !mark.is_empty() {
        result.push_str(&format!("<{prefix}pPr>"));
        if let Some(id) = style_id {
            // This identifier comes from the current file, not a built-in
            // English name; the document already knows how to display it.
            result.push_str(&format!(
                "<{prefix}pStyle {prefix}val=\"{}\"/>",
                escape(id)?
            ));
        }
        if let Some(props) = props {
            for child in props.elements() {
                if child.ns != W {
                    continue;
                }
                let keep = match child.name.as_str() {
                    "sectPr" | "pPrChange" | "outlineLvl" => false,
                    "pStyle" => keep_style,
                    "numPr" => list,
                    _ => true,
                };
                if keep {
                    if is_tracked {
                        let added = if child.is(W, "rPr") {
                            mark.as_str()
                        } else {
                            ""
                        };
                        result.push_str(&clean_properties(xml, positions, child, added)?);
                    } else {
                        result.push_str(raw(xml, positions, child)?);
                    }
                }
            }
        }
        if !mark.is_empty() && props.and_then(|props| props.child(W, "rPr")).is_none() {
            result.push_str(&format!("<{prefix}rPr>{mark}</{prefix}rPr>"));
        }
        result.push_str(&format!("</{prefix}pPr>"));
    }
    let visible_run = template.descendants().find(|node| {
        node.is(W, "r")
            && node.elements().any(|child| {
                child.ns == W && matches!(child.name.as_str(), "t" | "tab" | "br" | "cr")
            })
    });
    if !value.is_empty() {
        let mut run = format!("<{prefix}r>");
        if let Some(props) = visible_run.and_then(|node| node.child(W, "rPr")) {
            // A new run must not inherit the original run's change record.
            if is_tracked {
                run.push_str(&clean_properties(xml, positions, props, "")?);
            } else if props.child(W, "rPrChange").is_none() {
                run.push_str(raw(xml, positions, props)?);
            }
        }
        run.push_str(&content::elements(prefix, value)?);
        run.push_str(&format!("</{prefix}r>"));
        match tracking.as_mut() {
            Some(tracking) => result.push_str(&tracking.marked("ins", Some(&run))?),
            None => result.push_str(&run),
        }
    }
    result.push_str(&format!("</{prefix}p>"));
    Ok(result)
}

fn row(
    xml: &str,
    positions: &Positions,
    template: &Node,
    styles: &Styles,
    display: &str,
    mut tracking: Option<Tracking<'_>>,
) -> Result<String> {
    let pr = prefix(xml, positions, template)?;
    let cells: Vec<_> = cell_ranges(display)?
        .into_iter()
        .map(|range| display[range].replace("\\|", "|"))
        .collect();
    let mut column: usize = 0;
    let mut result = format!("<{pr}tr>");
    let mut mark = tracking
        .as_mut()
        .map(|tracking| tracking.marked("ins", None))
        .transpose()?;
    for node in template.elements() {
        if node.is(W, "trPr") || node.is(W, "tblPrEx") {
            if tracking.is_none()
                && node.descendants().any(|node| {
                    node.name.ends_with("Change") || matches!(node.name.as_str(), "ins" | "del")
                })
            {
                return Err(EditRefusal::UnsupportedStructure);
            }
            if node.is(W, "trPr") && mark.is_some() {
                result.push_str(&clean_properties(
                    xml,
                    positions,
                    node,
                    &mark.take().unwrap_or_default(),
                )?);
            } else if tracking.is_some() {
                result.push_str(&clean_properties(xml, positions, node, "")?);
            } else {
                result.push_str(raw(xml, positions, node)?);
            }
        } else if node.is(W, "tc") {
            if let Some(mark) = mark.take() {
                result.push_str(&format!("<{pr}trPr>{mark}</{pr}trPr>"));
            }
            let props = node.child(W, "tcPr");
            let val = super::super::styles::val;
            let span = props
                .and_then(|p| p.child(W, "gridSpan"))
                .and_then(val)
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);
            let merged = props.is_some_and(|p| {
                ["vMerge", "hMerge"]
                    .iter()
                    .any(|tag| p.child(W, tag).is_some())
            });
            // Replicating a vertical restart can change the cell of following
            // rows. A horizontal span is safe if all of its hidden slots stay empty.
            if merged {
                return Err(EditRefusal::MergedCell);
            }
            let end = column
                .checked_add(span)
                .filter(|&end| end <= cells.len())
                .ok_or(EditRefusal::TableColumns)?;
            if cells[column + 1..end].iter().any(|text| !text.is_empty()) {
                return Err(EditRefusal::MergedCell);
            }
            let p = node.child(W, "p").ok_or(EditRefusal::LastCellParagraph)?;
            if node
                .elements()
                .any(|node| !node.is(W, "tcPr") && !node.is(W, "p"))
            {
                return Err(EditRefusal::UnsupportedStructure);
            }
            result.push_str(&format!("<{pr}tc>"));
            if let Some(props) = props {
                if tracking.is_some() {
                    result.push_str(&clean_properties(xml, positions, props, "")?);
                } else {
                    result.push_str(raw(xml, positions, props)?);
                }
            }
            result.push_str(&paragraph(
                xml,
                positions,
                p,
                styles,
                &cells[column],
                None,
                false,
                tracking.as_mut().map(|tracking| Tracking {
                    names: tracking.names,
                    revisions: tracking.revisions,
                    paragraph_mark: ParagraphMark::None,
                }),
            )?);
            result.push_str(&format!("</{pr}tc>"));
            column = end;
        } else {
            return Err(EditRefusal::UnsupportedStructure);
        }
    }
    if column != cells.len() {
        return Err(EditRefusal::TableColumns);
    }
    result.push_str(&format!("</{pr}tr>"));
    Ok(result)
}

pub(super) fn cell_ranges(text: &str) -> Result<Vec<Range<usize>>> {
    if !text.starts_with('|') {
        return Err(EditRefusal::TableColumns);
    }
    let mut cells = Vec::new();
    let mut start = 1;
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((at, ch)) = chars.next() {
        match ch {
            '\\' if chars.peek().is_some_and(|&(_, ch)| ch == '|') => {
                chars.next();
            }
            '|' => {
                let cell = &text[start..at];
                if cell.len() < 2 || !cell.starts_with(' ') || !cell.ends_with(' ') {
                    return Err(EditRefusal::TableColumns);
                }
                cells.push(start + 1..at - 1);
                start = at + 1;
            }
            _ => {}
        }
    }
    if start != text.len() || cells.is_empty() {
        return Err(EditRefusal::TableColumns);
    }
    Ok(cells)
}

fn fill_cell(
    xml: &str,
    positions: &Positions,
    row: &Node,
    column: usize,
    value: &str,
    patches: &mut Patches,
    mut tracking: Option<Tracking<'_>>,
) -> Result<()> {
    let mut at = 0_usize;
    let val = super::super::styles::val;
    for cell in row.elements() {
        if cell.is(W, "trPr") || cell.is(W, "tblPrEx") {
            continue;
        }
        if !cell.is(W, "tc") {
            return Err(EditRefusal::UnsupportedStructure);
        }
        let props = cell.child(W, "tcPr");
        let span = props
            .and_then(|p| p.child(W, "gridSpan"))
            .and_then(val)
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        let end = at.checked_add(span).ok_or(EditRefusal::Damaged)?;
        if column >= end {
            at = end;
            continue;
        }
        if column != at
            || props.is_some_and(|p| {
                ["vMerge", "hMerge"].iter().any(|tag| {
                    p.child(W, tag)
                        .is_some_and(|node| val(node) != Some("restart"))
                })
            })
        {
            return Err(EditRefusal::MergedCell);
        }
        if cell
            .elements()
            .any(|node| !node.is(W, "tcPr") && !node.is(W, "p"))
        {
            return Err(EditRefusal::UnsupportedStructure);
        }
        let paragraph = cell.child(W, "p").ok_or(EditRefusal::LastCellParagraph)?;
        removable(paragraph)?;
        let range = positions.get(paragraph).ok_or(EditRefusal::Damaged)?;
        let pr = prefix(xml, positions, paragraph)?;
        let value = content::elements(pr, &value.replace("\\|", "|"))?;
        let run = format!("<{pr}r>{value}</{pr}r>");
        let run = match tracking.as_mut() {
            Some(tracking) => tracking.marked("ins", Some(&run))?,
            None => run,
        };
        if range.close == range.end {
            if !raw(xml, positions, paragraph)?.ends_with("/>") {
                return Err(EditRefusal::Damaged);
            }
            patches.replace(
                range.close as usize - 2..range.close as usize,
                format!(">{run}</{pr}p>"),
            );
        } else {
            let at = range.close as usize;
            patches.replace(at..at, run);
        }
        return Ok(());
    }
    Err(EditRefusal::TableColumns)
}

fn revision_property(child: &Node) -> bool {
    child.ns == W
        && (child.name.ends_with("Change")
            || matches!(
                child.name.as_str(),
                "ins" | "del" | "moveFrom" | "moveTo" | "cellIns" | "cellDel" | "cellMerge"
            ))
}

fn clean_properties(xml: &str, positions: &Positions, node: &Node, added: &str) -> Result<String> {
    let span = positions.get(node).ok_or(EditRefusal::Damaged)?;
    let text = raw(xml, positions, node)?;
    let mut patches = Patches::default();
    fn remove_history(
        node: &Node,
        positions: &Positions,
        start: u32,
        patches: &mut Patches,
    ) -> Result<()> {
        for child in node.elements() {
            if revision_property(child) {
                let child = positions.get(child).ok_or(EditRefusal::Damaged)?;
                patches.replace(
                    (child.start - start) as usize..(child.end - start) as usize,
                    String::new(),
                );
            } else {
                remove_history(child, positions, start, patches)?;
            }
        }
        Ok(())
    }
    remove_history(node, positions, span.start, &mut patches)?;
    if !added.is_empty() {
        let end = (span.close - span.start) as usize;
        if span.close == span.end {
            let prefix = prefix(xml, positions, node)?;
            patches.replace(end - 2..end, format!(">{added}</{prefix}{}>", node.name));
        } else {
            // The standard wants a paragraph's mark before its other run
            // properties, and a row's mark after its other row properties.
            let at = if node.is(W, "rPr") {
                (span.open - span.start) as usize
            } else {
                end
            };
            patches.replace(at..at, added.to_owned());
        }
    }
    String::from_utf8(patches.apply(text.as_bytes(), u64::MAX)?).map_err(|_| EditRefusal::Damaged)
}

pub(super) fn prefix<'a>(xml: &'a str, positions: &Positions, node: &Node) -> Result<&'a str> {
    let opened = raw(xml, positions, node)?
        .strip_prefix('<')
        .ok_or(EditRefusal::Damaged)?;
    let name = opened
        .split([' ', '\n', '\r', '\t', '/', '>'])
        .next()
        .ok_or(EditRefusal::Damaged)?;
    Ok(name
        .rsplit_once(':')
        .map_or("", |(prefix, _)| &name[..prefix.len() + 1]))
}

pub(super) fn raw<'a>(xml: &'a str, positions: &Positions, node: &Node) -> Result<&'a str> {
    let span = positions.get(node).ok_or(EditRefusal::Damaged)?;
    xml.get(span.start as usize..span.end as usize)
        .ok_or(EditRefusal::Damaged)
}
