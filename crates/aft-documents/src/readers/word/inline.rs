use std::collections::{HashMap, HashSet};

use super::styles::W;
use super::{branch, deleted};
use crate::package::{
    damaged, Line, Node, Ns, Origin, Positions, Relationships, Result, RunKind, UnreadParts,
};
use crate::{DocumentError, EditRefusal, GapKind, TextBuilder};

pub(super) fn control_refusal(node: &Node) -> Option<EditRefusal> {
    let props = node.child(W, "sdtPr").filter(|_| node.is(W, "sdt"))?;
    if ["date", "dropDownList", "comboBox"]
        .iter()
        .any(|name| props.child(W, name).is_some())
        || props.child(Ns::Word2010, "checkbox").is_some()
    {
        Some(EditRefusal::FormField)
    } else if ["dataBinding", "docPartObj", "docPartList"]
        .iter()
        .any(|name| props.child(W, name).is_some())
    {
        Some(EditRefusal::Computed)
    } else {
        None
    }
}

pub(super) fn math(node: &Node) -> bool {
    node.ns == Ns::Math && matches!(node.name.as_str(), "oMath" | "oMathPara")
}

pub(super) fn unrendered(node: &Node) -> bool {
    node.ns == W
        && matches!(
            node.name.as_str(),
            "altChunk" | "subDoc" | "contentPart" | "control"
        )
}

#[derive(Default)]
pub(super) struct Counts {
    deleted: u32,
    pictures: u32,
    objects: u32,
    charts: u32,
    unrendered: u32,
}

impl Counts {
    pub(super) fn emit(self, out: &mut TextBuilder) {
        for (kind, count) in [
            (GapKind::DeletedText, self.deleted),
            (GapKind::Picture, self.pictures),
            (GapKind::EmbeddedObject, self.objects),
            (GapKind::Chart, self.charts),
            (GapKind::UnreadPart, self.unrendered),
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
    positions: Option<&'a Positions>,
    blocked: Option<EditRefusal>,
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
            positions: None,
            blocked: None,
        }
    }

    pub(super) fn with_positions(mut self, positions: Option<&'a Positions>) -> Self {
        self.positions = positions;
        self
    }

    fn run(&self, node: &Node, line: &mut Line, text: &str, kind: RunKind) {
        if let Some(span) = self.positions.and_then(|positions| positions.get(node)) {
            let blocked = self
                .blocked
                .clone()
                .or_else(|| (!self.field.is_empty()).then_some(EditRefusal::Computed));
            line.push_origin(
                text,
                Origin::Run {
                    span,
                    offset: 0,
                    len: text.len(),
                    kind,
                    blocked,
                },
            );
        } else {
            line.push(text);
        }
    }

    fn protected(&mut self, node: &Node, line: &mut Line, reason: EditRefusal) -> Result<()> {
        let previous = self.blocked.replace(reason);
        let result = self.children(node, line);
        self.blocked = previous;
        result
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

    pub(super) fn node(&mut self, node: &Node, line: &mut Line) -> Result<()> {
        if deleted(node) {
            self.count_deleted();
        } else if node.is(Ns::Mc, "AlternateContent") {
            if let Some(choice) = branch(node) {
                self.protected(choice, line, EditRefusal::AlternateContent)?;
            }
        } else if math(node) {
            if self.visible() {
                Self::equation(node, line);
            }
        } else if unrendered(node) {
            self.count_unrendered();
        } else if node.ns != W {
            self.children(node, line)?;
        } else {
            match node.name.as_str() {
                "p" | "pPr" | "rPr" | "txbxContent" | "sectPr" | "instrText" | "delInstrText"
                | "delText" => {}
                "t" if self.visible() => self.run(node, line, &node.text(), RunKind::Text),
                "tab" if self.visible() => self.run(node, line, "\t", RunKind::Tab),
                "br" | "cr" if self.visible() => self.run(node, line, "<br>", RunKind::Break),
                "ptab" if self.visible() => line.push("\t"),
                "softHyphen" if self.visible() => line.character('\u{ad}'),
                "noBreakHyphen" if self.visible() => line.character('\u{2011}'),
                "sym" if self.visible() => {
                    if let Some(ch) = symbol(node) {
                        line.character(ch);
                    }
                }
                "fldChar" => self.field(node)?,
                "fldSimple" if self.positions.is_some() => {
                    self.protected(node, line, EditRefusal::Computed)?
                }
                "sdt" => match control_refusal(node).filter(|_| self.positions.is_some()) {
                    Some(reason) => self.protected(node, line, reason)?,
                    None => self.children(node, line)?,
                },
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
                        if line.recording() {
                            line.push_origin(
                                &format!("[^{number}]"),
                                Origin::Note {
                                    footnote,
                                    id: node.attr(W, "id").unwrap_or_default().into(),
                                    prefix: false,
                                },
                            );
                        } else {
                            line.push(&format!("[^{number}]"));
                        }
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
                                line.push_mark(" ", EditRefusal::Comment);
                            }
                            if line.recording() {
                                line.push_mark(text.text(), EditRefusal::Comment);
                            } else {
                                line.append(&text);
                            }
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

    pub(super) fn count_unrendered(&mut self) {
        self.counts.unrendered += 1;
    }

    fn equation(node: &Node, line: &mut Line) {
        if node.is(Ns::Math, "oMathPara") {
            let mut equations = node.children(Ns::Math, "oMath").peekable();
            if equations.peek().is_none() {
                line.push_mark("[equation]", EditRefusal::Equation);
            }
            for equation in equations {
                Self::equation(equation, line);
            }
            return;
        }
        let mut runs = node
            .descendants()
            .filter(|n| n.is(Ns::Math, "t"))
            .map(Node::text)
            .filter(|text| !text.is_empty())
            .peekable();
        let kind = EditRefusal::Equation;
        line.push_mark(
            if runs.peek().is_some() {
                "[equation: "
            } else {
                "[equation"
            },
            kind.clone(),
        );
        for text in runs {
            if line.is_cut() {
                break;
            }
            line.push_mark(&text, kind.clone());
        }
        line.push_mark("]", kind);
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
        let mut label = Line::positioned(line.remaining(), line.recording());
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
            line.push_mark("[", EditRefusal::LinkAddress);
            if line.recording() {
                line.escape_into(&label, |ch| match ch {
                    '[' => Some("\\["),
                    ']' => Some("\\]"),
                    '\\' => Some("\\\\"),
                    _ => None,
                });
            } else {
                for ch in label.text().chars() {
                    if line.is_cut() {
                        return Ok(());
                    }
                    if matches!(ch, '[' | ']' | '\\') {
                        line.push("\\");
                    }
                    line.character(ch);
                }
            }
            let start = line.text().len();
            line.push("](");
            if let Some(link) = link {
                url(line, link);
            }
            if let Some(anchor) = anchor.filter(|_| link.is_none_or(|link| !link.contains('#'))) {
                line.push("#");
                url(line, anchor);
            }
            line.push(")");
            if line.recording() {
                line.mark_from(start, Origin::Mark(EditRefusal::LinkAddress));
            }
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
        for block in super::paragraphs::blocks(node) {
            if line.is_cut() {
                break;
            }
            let child = match block {
                super::paragraphs::Block::Other(child) => child,
                super::paragraphs::Block::Paragraph(group) => {
                    let mut paragraph = Line::positioned(line.remaining(), line.recording());
                    for child in group.nodes() {
                        self.children(child, &mut paragraph)?;
                    }
                    if paragraph.is_cut() {
                        line.append(&paragraph);
                    } else if !paragraph.text().trim().is_empty() {
                        if *between {
                            line.push("<br>");
                        }
                        *between = true;
                        if line.recording() {
                            let start =
                                paragraph.text().len() - paragraph.text().trim_start().len();
                            line.append_slice(&paragraph, start..paragraph.text().trim_end().len());
                        } else {
                            line.push(paragraph.text().trim());
                        }
                    }
                    for child in group.nodes() {
                        self.note_boxes(child, line, between)?;
                    }
                    continue;
                }
            };
            if deleted(child) {
                self.count_deleted();
            } else if math(child) {
                if *between {
                    line.push("<br>");
                }
                self.node(child, line)?;
                *between = true;
            } else if unrendered(child) {
                self.count_unrendered();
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
        // Text boxes with Word paragraphs are read separately. Other drawings
        // can contain visible text, including SmartArt, WordArt and SVG.
        if node.descendants().any(|n| {
            n.is(Ns::Drawing, "t")
                || n.is(Ns::Vml, "textpath")
                || n.is(Ns::Drawing, "graphicData")
                    && n.attr(Ns::None, "uri").is_some_and(|uri| {
                        !["/picture", "/wordprocessingShape", "/wordprocessingGroup"]
                            .iter()
                            .any(|suffix| uri.ends_with(suffix))
                    })
                || matches!(n.name.as_str(), "svgBlip" | "relIds" | "model3d")
        }) {
            self.count_unrendered();
        }
        if let Some(alt) = alt {
            let start = line.text().len();
            line.push(if chart { "[chart: " } else { "[picture: " });
            line.push(alt);
            line.push("]");
            if line.recording() {
                line.mark_from(start, Origin::Mark(EditRefusal::Picture));
            }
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

pub(in crate::readers) fn safe_url(value: &str) -> bool {
    value.split_once(':').is_some_and(|(scheme, _)| {
        ["https", "http", "mailto", "ftp"]
            .iter()
            .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    })
}

pub(in crate::readers) fn url(line: &mut Line, value: &str) {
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
