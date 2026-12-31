use std::collections::{HashMap, HashSet};

use super::styles::W;
use super::{branch, deleted};
use crate::package::{damaged, Line, Node, Ns, Relationships, Result, UnreadParts};
use crate::{DocumentError, GapKind, TextBuilder};

#[derive(Default)]
pub(super) struct Counts {
    deleted: u32,
    pictures: u32,
    objects: u32,
    charts: u32,
}

impl Counts {
    pub(super) fn emit(self, out: &mut TextBuilder) {
        for (kind, count) in [
            (GapKind::DeletedText, self.deleted),
            (GapKind::Picture, self.pictures),
            (GapKind::EmbeddedObject, self.objects),
            (GapKind::Chart, self.charts),
        ] {
            if count != 0 {
                out.gap(kind, None, count);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Note<'a> {
    pub(super) footnote: bool,
    pub(super) node: &'a Node,
}

pub(super) struct References<'a> {
    comments: HashMap<&'a str, &'a Node>,
    footnotes: HashMap<&'a str, &'a Node>,
    endnotes: HashMap<&'a str, &'a Node>,
    shown_comments: HashSet<&'a str>,
    note_numbers: HashMap<(bool, &'a str), usize>,
    notes: Vec<Note<'a>>,
}

impl<'a> References<'a> {
    pub(super) fn new(
        comments: Option<&'a Node>,
        footnotes: Option<&'a Node>,
        endnotes: Option<&'a Node>,
        unread: &mut UnreadParts,
    ) -> Result<Self> {
        Ok(Self {
            comments: unread
                .recover("comments", index(comments, "comments", "comment"))?
                .unwrap_or_default(),
            footnotes: unread
                .recover("footnotes", index(footnotes, "footnotes", "footnote"))?
                .unwrap_or_default(),
            endnotes: unread
                .recover("endnotes", index(endnotes, "endnotes", "endnote"))?
                .unwrap_or_default(),
            shown_comments: HashSet::new(),
            note_numbers: HashMap::new(),
            notes: Vec::new(),
        })
    }

    fn add_note(&mut self, footnote: bool, id: &str) -> Result<usize> {
        let notes = if footnote {
            &self.footnotes
        } else {
            &self.endnotes
        };
        let (&id, &node) = notes
            .get_key_value(id)
            .ok_or_else(|| damaged("missing Word note"))?;
        Ok(*self.note_numbers.entry((footnote, id)).or_insert_with(|| {
            self.notes.push(Note { footnote, node });
            self.notes.len()
        }))
    }

    fn comment(&mut self, id: &str) -> Result<Option<&'a Node>> {
        let (&id, &comment) = self
            .comments
            .get_key_value(id)
            .ok_or_else(|| damaged("missing Word comment"))?;
        Ok(self.shown_comments.insert(id).then_some(comment))
    }

    pub(super) fn notes(&self) -> Vec<Note<'a>> {
        self.notes.clone()
    }
}

fn index<'a>(
    root: Option<&'a Node>,
    parent: &str,
    tag: &'static str,
) -> Result<HashMap<&'a str, &'a Node>> {
    let mut result = HashMap::new();
    if let Some(root) = root {
        if !root.is(W, parent) {
            return Err(damaged("invalid Word notes or comments part"));
        }
        for node in root.children(W, tag) {
            if result.insert(node.required(W, "id")?, node).is_some() {
                return Err(damaged("duplicate Word note or comment id"));
            }
        }
    }
    Ok(result)
}

pub(super) struct Inline<'a, 'notes> {
    rels: &'a Relationships,
    refs: &'a mut References<'notes>,
    counts: &'a mut Counts,
    pub(super) unread: &'a mut UnreadParts,
    field: Vec<bool>,
    allow_refs: bool,
    limit: usize,
}

impl<'a, 'notes> Inline<'a, 'notes> {
    pub(super) fn new(
        rels: &'a Relationships,
        refs: &'a mut References<'notes>,
        counts: &'a mut Counts,
        unread: &'a mut UnreadParts,
        allow_refs: bool,
        limit: usize,
    ) -> Self {
        Self {
            rels,
            refs,
            counts,
            unread,
            field: Vec::new(),
            allow_refs,
            limit,
        }
    }

    pub(super) fn count_deleted(&mut self) {
        self.counts.deleted += 1;
    }

    pub(super) fn children(&mut self, node: &Node, line: &mut Line) -> Result<()> {
        for child in node.elements() {
            if line.is_cut() {
                break;
            }
            self.node(child, line)?;
        }
        Ok(())
    }

    fn node(&mut self, node: &Node, line: &mut Line) -> Result<()> {
        if deleted(node) {
            self.count_deleted();
        } else if node.is(Ns::Mc, "AlternateContent") {
            if let Some(choice) = branch(node) {
                self.children(choice, line)?;
            }
        } else if node.ns != W {
            self.children(node, line)?;
        } else {
            match node.name.as_str() {
                "p" | "pPr" | "rPr" | "txbxContent" | "sectPr" | "instrText" | "delInstrText"
                | "delText" => {}
                "t" if self.visible() => line.push(&node.text()),
                "tab" | "ptab" if self.visible() => line.push("\t"),
                "br" | "cr" if self.visible() => line.push("<br>"),
                "softHyphen" if self.visible() => line.character('\u{ad}'),
                "noBreakHyphen" if self.visible() => line.character('\u{2011}'),
                "sym" if self.visible() => {
                    if let Some(ch) = symbol(node) {
                        line.character(ch);
                    }
                }
                "fldChar" => self.field(node)?,
                "hyperlink" => self.link(node, line)?,
                "footnoteReference" | "endnoteReference" if self.visible() => {
                    if !self.allow_refs {
                        return Err(damaged("nested Word note reference"));
                    }
                    let footnote = node.name == "footnoteReference";
                    let number = node
                        .required(W, "id")
                        .and_then(|id| self.refs.add_note(footnote, id));
                    if let Some(number) = self
                        .unread
                        .recover(if footnote { "footnotes" } else { "endnotes" }, number)?
                    {
                        line.push(&format!("[^{number}]"));
                    }
                }
                "commentReference" | "commentRangeEnd" if self.allow_refs && self.visible() => {
                    let comment = node.required(W, "id").and_then(|id| self.refs.comment(id));
                    if let Some(Some(comment)) = self.unread.recover("comments", comment)? {
                        let mut text = Line::new(line.remaining());
                        let comment = self.comment(comment, &mut text);
                        if self.unread.recover("comments", comment)?.is_some() {
                            if !line.text().is_empty()
                                && !line.text().ends_with(char::is_whitespace)
                            {
                                line.push(" ");
                            }
                            line.append(&text);
                        }
                    }
                }
                "drawing" | "pict" if self.visible() => self.drawing(node, line),
                "object" if self.visible() => self.counts.objects += 1,
                _ => self.children(node, line)?,
            }
        }
        Ok(())
    }

    fn visible(&self) -> bool {
        self.field.iter().all(|shown| *shown)
    }

    fn field(&mut self, node: &Node) -> Result<()> {
        match node.attr(W, "fldCharType") {
            Some("begin") => {
                if self.field.len() == 128 {
                    return Err(DocumentError::ReaderEnded {
                        what: "Word field nesting limit reached".into(),
                    });
                }
                self.field.push(false);
            }
            Some("separate") => {
                if let Some(shown) = self.field.last_mut() {
                    *shown = true;
                }
            }
            Some("end") => {
                self.field.pop();
            }
            _ => {}
        }
        Ok(())
    }

    fn link(&mut self, node: &Node, line: &mut Line) -> Result<()> {
        let mut label = Line::new(line.remaining());
        self.children(node, &mut label)?;
        if label.is_cut() || label.text().is_empty() {
            line.append(&label);
            return Ok(());
        }
        let link = node
            .attr(Ns::Rel, "id")
            .and_then(|id| self.rels.hyperlink(id))
            .filter(|url| safe_url(url));
        let anchor = node.attr(W, "anchor").filter(|anchor| !anchor.is_empty());
        if link.is_none() && anchor.is_none() {
            line.append(&label);
        } else {
            line.push("[");
            for ch in label.text().chars() {
                if line.is_cut() {
                    return Ok(());
                }
                if matches!(ch, '[' | ']' | '\\') {
                    line.push("\\");
                }
                line.character(ch);
            }
            line.push("](");
            if let Some(link) = link {
                url(line, link);
            }
            if let Some(anchor) = anchor.filter(|_| link.is_none_or(|link| !link.contains('#'))) {
                line.push("#");
                url(line, anchor);
            }
            line.push(")");
        }
        Ok(())
    }

    fn comment(&mut self, node: &Node, line: &mut Line) -> Result<()> {
        line.push("[comment, ");
        line.push(
            node.attr(W, "author")
                .filter(|author| !author.is_empty())
                .unwrap_or("unknown"),
        );
        line.push(": ");
        let mut context = Inline::new(
            self.rels,
            self.refs,
            self.counts,
            self.unread,
            false,
            self.limit,
        );
        context.note(node, line)?;
        line.push("]");
        Ok(())
    }

    pub(super) fn note(&mut self, node: &Node, line: &mut Line) -> Result<()> {
        self.note_blocks(node, line, &mut false)
    }

    fn note_blocks(&mut self, node: &Node, line: &mut Line, between: &mut bool) -> Result<()> {
        for child in node.elements() {
            if line.is_cut() {
                break;
            }
            if deleted(child) {
                self.count_deleted();
            } else if child.is(W, "p") {
                let mut paragraph = Line::new(line.remaining());
                self.children(child, &mut paragraph)?;
                if paragraph.is_cut() {
                    line.append(&paragraph);
                } else if !paragraph.text().trim().is_empty() {
                    if *between {
                        line.push("<br>");
                    }
                    *between = true;
                    line.push(paragraph.text().trim());
                }
                self.note_boxes(child, line, between)?;
            } else if child.is(Ns::Mc, "AlternateContent") {
                if let Some(choice) = branch(child) {
                    self.note_blocks(choice, line, between)?;
                }
            } else {
                self.note_blocks(child, line, between)?;
            }
        }
        Ok(())
    }

    fn note_boxes(&mut self, node: &Node, line: &mut Line, between: &mut bool) -> Result<()> {
        for child in node.elements() {
            if line.is_cut() {
                break;
            }
            if deleted(child) {
                continue;
            }
            if child.is(W, "txbxContent") {
                self.note_blocks(child, line, between)?;
            } else if child.is(Ns::Mc, "AlternateContent") {
                if let Some(choice) = branch(child) {
                    self.note_boxes(choice, line, between)?;
                }
            } else {
                self.note_boxes(child, line, between)?;
            }
        }
        Ok(())
    }

    fn drawing(&mut self, node: &Node, line: &mut Line) {
        let picture = node.descendant(Ns::Drawing, "blip").is_some()
            || node.descendant(Ns::Vml, "imagedata").is_some();
        let chart = node.descendant(Ns::Chart, "chart").is_some();
        let alt = node
            .descendants()
            .filter(|n| matches!(n.name.as_str(), "docPr" | "cNvPr" | "shape"))
            .find_map(|n| {
                ["descr", "alt", "title"]
                    .iter()
                    .find_map(|name| n.attr(Ns::None, name).filter(|alt| !alt.trim().is_empty()))
            });
        if chart {
            self.counts.charts += 1;
        } else if picture || alt.is_some() {
            self.counts.pictures += 1;
        }
        if let Some(alt) = alt {
            line.push(if chart { "[chart: " } else { "[picture: " });
            line.push(alt);
            line.push("]");
        }
    }
}

fn symbol(node: &Node) -> Option<char> {
    let code = u32::from_str_radix(node.attr(W, "char")?, 16).ok()?;
    let font = node.attr(W, "font").unwrap_or_default();
    match (code, font) {
        (0xf0b7, "Symbol") => Some('•'),
        (0xf0a7, "Wingdings") => Some('▪'),
        (0xf0fc, "Wingdings") => Some('✓'),
        _ => char::from_u32(code),
    }
}

fn safe_url(value: &str) -> bool {
    value.split_once(':').is_some_and(|(scheme, _)| {
        ["https", "http", "mailto", "ftp"]
            .iter()
            .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    })
}

fn url(line: &mut Line, value: &str) {
    for ch in value.chars() {
        if line.is_cut() {
            break;
        }
        if ch.is_ascii()
            && (ch.is_ascii_whitespace()
                || ch.is_ascii_control()
                || matches!(ch, '(' | ')' | '\\' | '<' | '>'))
        {
            line.push(&format!("%{:02X}", ch as u8));
        } else {
            line.character(ch);
        }
    }
}
