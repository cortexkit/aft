mod edit;
mod inline;
pub(super) use inline::{safe_url, url as write_url};
mod numbering;
pub(super) use numbering::formatted as format_number;
mod paragraphs;
mod styles;

use std::collections::{HashMap, HashSet};

use self::inline::{Counts, Inline, References};
use self::numbering::{ListState, Numbering};
use self::styles::{val, Styles, W};
use crate::package::{
    damaged, Line, Node, Ns, Origin, Package, Piece, Positions, Relationships, Result, Span, Tree,
    UnreadParts,
};
use crate::{
    DocumentError, DocumentText, EditRefusal, Format, Limits, Locator, PartKind, TextBuilder,
};

pub(crate) use edit::edit;

const WORD_TYPES: &[&str] = &[
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.template.main+xml",
    "application/vnd.ms-word.document.macroEnabled.main+xml",
];

pub fn read(bytes: &[u8], limits: &Limits) -> Result<DocumentText> {
    read_inner(bytes, limits, None)
}

fn read_inner(
    bytes: &[u8],
    limits: &Limits,
    mut places: Option<&mut Places>,
) -> Result<DocumentText> {
    let mut package = Package::open(bytes, limits)?;
    let mut unread = UnreadParts::default();
    let (entry, title) = package.office_main(WORD_TYPES, &mut unread)?;
    let doc = if places.is_some() {
        package.positioned_xml(&entry)?
    } else {
        package.xml(&entry)?
    };
    if !doc.is(W, "document") {
        return Err(damaged("invalid Word document part"));
    }
    let body = doc
        .child(W, "body")
        .ok_or_else(|| damaged("missing Word document body"))?;
    let rels = unread
        .recover("document relationships", package.relationships(&entry))?
        .unwrap_or_default();
    let styles =
        read_related(&mut package, &rels, &mut unread, "styles", Styles::read)?.unwrap_or_default();
    let numbering = read_related(
        &mut package,
        &rels,
        &mut unread,
        "numbering",
        Numbering::read,
    )?
    .unwrap_or_default();
    let positioned = places.is_some();
    let mut related = |kind, positioned| {
        unread
            .recover(
                kind,
                related_with_places(&mut package, &rels, kind, positioned),
            )
            .map(Option::flatten)
    };
    let comments = related("comments", false)?;
    let footnotes = related("footnotes", positioned)?;
    let endnotes = related("endnotes", positioned)?;
    let mut refs = References::new(
        comments.as_deref(),
        footnotes.as_deref(),
        endnotes.as_deref(),
        &mut unread,
    )?;
    let mut out = TextBuilder::new(limits.text_bytes);
    let mut counts = Counts::default();
    let mut seen = HashSet::new();
    let options = Options {
        styles: &styles,
        numbering: &numbering,
        limit: limits.text_bytes,
    };
    let main = Source {
        entry: &entry,
        rels: &rels,
        indices: indices(&doc),
        positions: doc.positions(),
    };
    Render::new(
        &options,
        &main,
        &mut out,
        &mut refs,
        &mut counts,
        &mut unread,
        places.as_deref_mut(),
    )
    .blocks(body)?;

    if !out.is_full() {
        render_notes(
            &mut package,
            &rels,
            &mut refs,
            &mut counts,
            &mut unread,
            limits.text_bytes,
            &mut out,
            places.as_deref_mut(),
            [
                footnotes.as_ref().and_then(Tree::positions),
                endnotes.as_ref().and_then(Tree::positions),
            ],
        )?;
    }

    for section in body.descendants().filter(|node| node.is(W, "sectPr")) {
        if out.is_full() {
            break;
        }
        for reference in section.elements() {
            let (kind, tag, part) = match reference.name.as_str() {
                "headerReference" if reference.ns == W => ("header", "hdr", PartKind::Header),
                "footerReference" if reference.ns == W => ("footer", "ftr", PartKind::Footer),
                _ => continue,
            };
            let entry = reference
                .required(Ns::Rel, "id")
                .and_then(|id| rels.entry(id, kind));
            let Some(entry) = unread.recover(kind, entry)? else {
                continue;
            };
            if !seen.insert(entry) {
                continue;
            }
            let root =
                typed_part_with_places(&mut package, entry, kind, positioned).and_then(|root| {
                    if root.is(W, tag) {
                        Ok(root)
                    } else {
                        Err(damaged("invalid Word header or footer part"))
                    }
                });
            let Some(root) = unread.recover(kind, root)? else {
                continue;
            };
            let rels = unread
                .recover(kind, package.relationships(entry))?
                .unwrap_or_default();
            let source = Source {
                entry,
                rels: &rels,
                indices: indices(&root),
                positions: root.positions(),
            };
            out.begin(
                part,
                kind,
                None,
                1,
                Locator::WordPart {
                    entry: entry.into(),
                },
            );
            let result = Render::new(
                &options,
                &source,
                &mut out,
                &mut refs,
                &mut counts,
                &mut unread,
                places.as_deref_mut(),
            )
            .blocks(&root);
            unread.recover(kind, result)?;
        }
    }
    counts.emit(&mut out);
    unread.emit(&mut out);
    Ok(out.finish(Format::Word, title))
}

#[allow(clippy::too_many_arguments)]
fn render_notes(
    package: &mut Package<'_>,
    rels: &Relationships,
    refs: &mut References<'_>,
    counts: &mut Counts,
    unread: &mut UnreadParts,
    limit: usize,
    out: &mut TextBuilder,
    mut places: Option<&mut Places>,
    positions: [Option<&Positions>; 2],
) -> Result<()> {
    let notes = refs.notes();
    if notes.is_empty() {
        return Ok(());
    }
    out.space();
    let foot_rels = unread
        .recover(
            "footnotes",
            related_rels(
                package,
                rels,
                "footnotes",
                notes.iter().any(|note| note.footnote),
            ),
        )?
        .unwrap_or_default();
    let end_rels = unread
        .recover(
            "endnotes",
            related_rels(
                package,
                rels,
                "endnotes",
                notes.iter().any(|note| !note.footnote),
            ),
        )?
        .unwrap_or_default();
    for (index, note) in notes.into_iter().enumerate() {
        if out.is_full() {
            break;
        }
        let note_rels = if note.footnote { &foot_rels } else { &end_rels };
        let mut line = Line::positioned(limit, places.is_some());
        let prefix = format!("[^{}]: ", index + 1);
        if places.is_some() {
            line.push_origin(
                &prefix,
                Origin::Note {
                    footnote: note.footnote,
                    id: note.node.attr(W, "id").unwrap_or_default().into(),
                    prefix: true,
                },
            );
        } else {
            line.push(&prefix);
        }
        let positions = positions[usize::from(!note.footnote)];
        let result = Inline::new(note_rels, refs, counts, unread, false, limit)
            .with_positions(positions)
            .note(note.node, &mut line);
        if unread
            .recover(
                if note.footnote {
                    "footnotes"
                } else {
                    "endnotes"
                },
                result,
            )?
            .is_some()
        {
            if let Some(places) = places.as_deref_mut() {
                let part = rels
                    .one(if note.footnote {
                        "footnotes"
                    } else {
                        "endnotes"
                    })?
                    .unwrap_or_default();
                places.emit(
                    out,
                    line,
                    part,
                    positions.and_then(|positions| positions.get(note.node)),
                    Block::Note,
                )?;
            } else {
                line.emit(out);
            }
        }
    }
    Ok(())
}

fn read_related<T>(
    package: &mut Package<'_>,
    rels: &Relationships,
    unread: &mut UnreadParts,
    kind: &str,
    decode: impl FnOnce(&Node) -> Result<T>,
) -> Result<Option<T>> {
    let part =
        related(package, rels, kind).and_then(|part| part.as_deref().map(decode).transpose());
    Ok(unread.recover(kind, part)?.flatten())
}

fn related(package: &mut Package<'_>, rels: &Relationships, kind: &str) -> Result<Option<Tree>> {
    related_with_places(package, rels, kind, false)
}

fn related_with_places(
    package: &mut Package<'_>,
    rels: &Relationships,
    kind: &str,
    positioned: bool,
) -> Result<Option<Tree>> {
    rels.one(kind)?
        .map(|entry| typed_part_with_places(package, entry, kind, positioned))
        .transpose()
}

fn typed_part_with_places(
    package: &mut Package<'_>,
    entry: &str,
    kind: &str,
    positioned: bool,
) -> Result<Tree> {
    package.typed_xml_with_places(
        entry,
        &format!("application/vnd.openxmlformats-officedocument.wordprocessingml.{kind}+xml"),
        positioned,
    )
}

fn related_rels(
    package: &mut Package<'_>,
    rels: &Relationships,
    kind: &str,
    used: bool,
) -> Result<Relationships> {
    if used {
        if let Some(entry) = rels.one(kind)? {
            return package.relationships(entry);
        }
    }
    Ok(Relationships::default())
}

fn indices(root: &Node) -> HashMap<*const Node, u32> {
    // This is the XML order, not the Markdown order. Even a paragraph in an
    // omitted revision, merge continuation or alternate branch has an index.
    root.descendants()
        .filter(|node| node.is(W, "p"))
        .enumerate()
        .map(|(index, node)| (std::ptr::from_ref(node), index as u32))
        .collect()
}

fn deleted(node: &Node) -> bool {
    node.ns == W && matches!(node.name.as_str(), "del" | "moveFrom")
}

fn deleted_row(row: &Node) -> bool {
    row.child(W, "trPr")
        .is_some_and(|props| props.child(W, "del").is_some())
}

fn branch(node: &Node) -> Option<&Node> {
    node.child(Ns::Mc, "Choice")
        .or_else(|| node.child(Ns::Mc, "Fallback"))
}

struct Options<'a> {
    styles: &'a Styles,
    numbering: &'a Numbering,
    limit: usize,
}

struct Source<'a> {
    entry: &'a str,
    rels: &'a Relationships,
    indices: HashMap<*const Node, u32>,
    positions: Option<&'a Positions>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Block {
    Paragraph,
    Row,
    Note,
}

struct PlacedLine {
    entry: std::sync::Arc<str>,
    span: Option<Span>,
    joined: Vec<Span>,
    block: Block,
    pieces: Vec<Piece>,
}

#[derive(Default)]
struct Places {
    entries: HashSet<std::sync::Arc<str>>,
    lines: HashMap<usize, PlacedLine>,
    cost: usize,
}

impl Places {
    fn emit(
        &mut self,
        out: &mut TextBuilder,
        line: Line,
        entry: &str,
        span: Option<Span>,
        block: Block,
    ) -> Result<bool> {
        let index = out.line_index();
        let emitted = line.emit(out);
        if emitted {
            let pieces = line.into_pieces();
            self.cost += std::mem::size_of::<PlacedLine>()
                + pieces.capacity() * std::mem::size_of::<Piece>();
            if self.cost > 96 << 20 {
                return Err(DocumentError::ReaderEnded {
                    what: "Word text places limit reached".into(),
                });
            }
            let entry = if let Some(entry) = self.entries.get(entry) {
                entry.clone()
            } else {
                let entry: std::sync::Arc<str> = entry.into();
                self.entries.insert(entry.clone());
                entry
            };
            self.lines.insert(
                index,
                PlacedLine {
                    entry,
                    span,
                    joined: Vec::new(),
                    block,
                    pieces,
                },
            );
        }
        Ok(emitted)
    }
}

struct Heading {
    index: u32,
    level: u8,
    label: String,
}

struct Render<'a, 'notes> {
    options: &'a Options<'a>,
    source: &'a Source<'a>,
    out: &'a mut TextBuilder,
    inline: Inline<'a, 'notes>,
    lists: ListState,
    places: Option<&'a mut Places>,
}

impl<'a, 'notes> Render<'a, 'notes> {
    fn new(
        options: &'a Options<'a>,
        source: &'a Source<'a>,
        out: &'a mut TextBuilder,
        refs: &'a mut References<'notes>,
        counts: &'a mut Counts,
        unread: &'a mut UnreadParts,
        places: Option<&'a mut Places>,
    ) -> Self {
        Self {
            options,
            source,
            out,
            inline: Inline::new(source.rels, refs, counts, unread, true, options.limit)
                .with_positions(source.positions),
            lists: ListState::default(),
            places,
        }
    }

    fn blocks(&mut self, root: &Node) -> Result<()> {
        for block in paragraphs::blocks(root) {
            if self.out.is_full() {
                break;
            }
            let child = match block {
                paragraphs::Block::Other(child) => child,
                paragraphs::Block::Paragraph(group) => {
                    let (line, heading) = self.paragraph(&group, self.options.limit)?;
                    if let Some(heading) = heading {
                        self.begin(heading);
                    }
                    if line.text().trim().is_empty() && !line.is_cut() {
                        self.out.space();
                    } else {
                        let index = self.out.line_index();
                        if self.emit_at(line, group.single(), Block::Paragraph)? {
                            if let Some((line, positions)) = self
                                .places
                                .as_deref_mut()
                                .and_then(|places| places.lines.get_mut(&index))
                                .zip(self.source.positions)
                                .filter(|(line, _)| line.span.is_none())
                            {
                                line.joined
                                    .extend(group.nodes().filter_map(|node| positions.get(node)));
                            }
                        }
                    }
                    for paragraph in group.nodes() {
                        self.text_boxes(paragraph, None)?;
                    }
                    continue;
                }
            };
            if deleted(child) {
                self.inline.count_deleted();
            } else if inline::math(child) {
                let mut line = Line::positioned(self.options.limit, self.places.is_some());
                self.inline.node(child, &mut line)?;
                if !line.text().is_empty() || line.is_cut() {
                    self.emit_at(line, Some(child), Block::Paragraph)?;
                }
            } else if inline::unrendered(child) {
                self.inline.count_unrendered();
            } else if child.is(W, "tbl") {
                self.table(child)?;
            } else if child.is(Ns::Mc, "AlternateContent") {
                if let Some(choice) = branch(child) {
                    self.blocks(choice)?;
                }
            } else {
                self.blocks(child)?;
            }
        }
        Ok(())
    }

    fn emit_at(&mut self, line: Line, node: Option<&Node>, block: Block) -> Result<bool> {
        match self.places.as_deref_mut() {
            Some(places) => places.emit(
                self.out,
                line,
                self.source.entry,
                node.and_then(|node| self.source.positions?.get(node)),
                block,
            ),
            None => Ok(line.emit(self.out)),
        }
    }

    fn begin(&mut self, heading: Heading) {
        self.out.begin(
            PartKind::Heading,
            heading.label,
            None,
            heading.level,
            Locator::Paragraph {
                entry: self.source.entry.to_owned(),
                index: heading.index,
            },
        );
    }

    fn paragraph(
        &mut self,
        group: &paragraphs::Paragraph<'_>,
        limit: usize,
    ) -> Result<(Line, Option<Heading>)> {
        let node = group.last();
        let (props, style) = self.options.styles.paragraph(node);
        let mut text = Line::positioned(limit, self.places.is_some());
        for paragraph in group.nodes() {
            self.inline.children(paragraph, &mut text)?;
        }
        let mut line = Line::positioned(limit, self.places.is_some());
        let heading = props
            .outline
            .filter(|&level| level < 9)
            .filter(|_| !text.text().trim().is_empty())
            .and_then(|level| {
                self.source
                    .indices
                    .get(&std::ptr::from_ref(node))
                    .map(|&index| Heading {
                        index,
                        level: level + 1,
                        label: text.text().trim().to_owned(),
                    })
            });
        if let Some(heading) = &heading {
            line.push_mark(
                &"#".repeat(usize::from(heading.level.min(6))),
                EditRefusal::HeadingMark,
            );
            line.push_mark(" ", EditRefusal::HeadingMark);
        }
        let prefix = self
            .options
            .numbering
            .prefix(props, style, &mut self.lists, &mut line);
        self.inline.unread.recover("numbering", prefix)?;
        line.append(&text);
        Ok((line, heading))
    }

    fn table(&mut self, table: &Node) -> Result<()> {
        self.out.space();
        let mut first = true;
        self.rows(table, &mut first)?;
        self.out.space();
        Ok(())
    }

    fn rows(&mut self, root: &Node, first: &mut bool) -> Result<()> {
        for node in root.elements() {
            if self.out.is_full() {
                break;
            }
            if node.is(W, "tr") && deleted_row(node) {
                self.inline.count_deleted();
            } else if node.is(W, "tr") {
                let mut pending = Cell::new(self.options.limit, self.places.is_some());
                pending.line.push_mark("|", EditRefusal::TableColumns);
                let mut columns = 0;
                self.row(node, &mut pending, &mut columns)?;
                for heading in pending.headings {
                    self.begin(heading);
                }
                if !self.emit_at(pending.line, Some(node), Block::Row)? {
                    break;
                }
                if *first {
                    *first = false;
                    let mut separator = Line::new(self.options.limit);
                    separator.push("|");
                    for _ in 0..columns {
                        separator.push(" --- |");
                    }
                    separator.emit(self.out);
                }
            } else if deleted(node) {
                self.inline.count_deleted();
            } else if node.is(Ns::Mc, "AlternateContent") {
                if let Some(choice) = branch(node) {
                    self.rows(choice, first)?;
                }
            } else {
                self.rows(node, first)?;
            }
        }
        Ok(())
    }

    fn row(&mut self, root: &Node, pending: &mut Cell, columns: &mut u32) -> Result<()> {
        for node in root.elements() {
            if pending.line.is_cut() {
                break;
            }
            if node.is(W, "tc") {
                let props = node.child(W, "tcPr");
                let continuation = ["vMerge", "hMerge"].iter().any(|name| {
                    props
                        .and_then(|props| props.child(W, name))
                        .is_some_and(|merge| val(merge) != Some("restart"))
                });
                pending.line.push_mark(
                    " ",
                    if continuation {
                        EditRefusal::MergedCell
                    } else {
                        EditRefusal::TableColumns
                    },
                );
                if !continuation {
                    let mut cell = Cell::new(pending.line.remaining(), self.places.is_some());
                    self.cell(node, &mut cell)?;
                    pending.line.push_cell(&cell.line);
                    pending.headings.extend(cell.headings);
                }
                pending.line.push_mark(" |", EditRefusal::TableColumns);
                let span = props
                    .and_then(|props| props.child(W, "gridSpan"))
                    .and_then(val)
                    .and_then(|n| n.parse::<u32>().ok())
                    .unwrap_or(1)
                    .max(1);
                *columns = columns
                    .checked_add(span)
                    .filter(|n| *n <= 16_384)
                    .ok_or_else(|| DocumentError::ReaderEnded {
                        what: "Word table column limit reached".into(),
                    })?;
                for _ in 1..span {
                    pending.line.push_mark("  |", EditRefusal::MergedCell);
                }
            } else if deleted(node) {
                self.inline.count_deleted();
            } else if node.is(Ns::Mc, "AlternateContent") {
                if let Some(choice) = branch(node) {
                    self.row(choice, pending, columns)?;
                }
            } else {
                self.row(node, pending, columns)?;
            }
        }
        Ok(())
    }

    fn cell(&mut self, root: &Node, pending: &mut Cell) -> Result<()> {
        for block in paragraphs::blocks(root) {
            if pending.line.is_cut() {
                break;
            }
            let child = match block {
                paragraphs::Block::Other(child) => child,
                paragraphs::Block::Paragraph(group) => {
                    if !pending.line.text().is_empty() {
                        pending
                            .line
                            .push_mark("<br>", EditRefusal::LastCellParagraph);
                    }
                    let (line, heading) = self.paragraph(&group, pending.line.remaining())?;
                    pending.line.append(&line);
                    pending.headings.extend(heading);
                    for paragraph in group.nodes() {
                        self.text_boxes(paragraph, Some(pending))?;
                    }
                    continue;
                }
            };
            if deleted(child) {
                self.inline.count_deleted();
            } else if inline::math(child) || inline::unrendered(child) {
                if inline::math(child) && !pending.line.text().is_empty() {
                    pending
                        .line
                        .push_mark("<br>", EditRefusal::LastCellParagraph);
                }
                self.inline.node(child, &mut pending.line)?;
            } else if child.is(W, "tbl") {
                pending.line.push(" [nested table: ");
                self.flatten_table(child, pending)?;
                pending.line.push("]");
            } else if child.is(Ns::Mc, "AlternateContent") {
                if let Some(choice) = branch(child) {
                    self.cell(choice, pending)?;
                }
            } else {
                self.cell(child, pending)?;
            }
        }
        Ok(())
    }

    fn flatten_table(&mut self, table: &Node, pending: &mut Cell) -> Result<()> {
        for (index, row) in table
            .children(W, "tr")
            .filter(|row| !deleted_row(row))
            .enumerate()
        {
            if pending.line.is_cut() {
                break;
            }
            if index != 0 {
                pending.line.push("; ");
            }
            for (index, node) in row.children(W, "tc").enumerate() {
                if pending.line.is_cut() {
                    break;
                }
                if index != 0 {
                    pending.line.push(" / ");
                }
                let mut cell = Cell::new(pending.line.remaining(), self.places.is_some());
                self.cell(node, &mut cell)?;
                pending.line.append(&cell.line);
                pending.headings.extend(cell.headings);
            }
        }
        Ok(())
    }

    fn text_boxes(&mut self, root: &Node, mut pending: Option<&mut Cell>) -> Result<()> {
        for node in root.elements() {
            if self.out.is_full() || matches!(pending.as_deref(), Some(cell) if cell.line.is_cut())
            {
                break;
            }
            if deleted(node) {
                continue;
            }
            if node.is(W, "txbxContent") {
                match pending.as_deref_mut() {
                    Some(cell) => self.cell(node, cell)?,
                    None => self.blocks(node)?,
                }
            } else if node.is(Ns::Mc, "AlternateContent") {
                if let Some(choice) = branch(node) {
                    self.text_boxes(choice, pending.as_deref_mut())?;
                }
            } else {
                self.text_boxes(node, pending.as_deref_mut())?;
            }
        }
        Ok(())
    }
}

struct Cell {
    line: Line,
    headings: Vec<Heading>,
}

impl Cell {
    fn new(limit: usize, positioned: bool) -> Self {
        Self {
            line: Line::positioned(limit, positioned),
            headings: Vec::new(),
        }
    }
}
