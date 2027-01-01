use std::collections::HashMap;

use super::{lists::Lists, paragraph, Styles, CONTENT, STYLES};
use crate::package::{Content, Line, Node, Ns, Result};
use crate::readers::word::{safe_url, write_url};
use crate::{GapKind, Locator, PartKind, TextBuilder};

pub(super) struct Render<'a, 'out> {
    pub(super) styles: &'out Styles<'a>,
    pub(super) out: &'out mut TextBuilder,
    pub(super) lists: Lists<'a>,
    pub(super) slide: Option<u32>,
    indices: HashMap<*const Node, u32>,
    entry: &'static str,
    notes: Vec<&'a Node>,
    in_note: bool,
}

impl<'a, 'out> Render<'a, 'out> {
    pub(super) fn new(
        styles: &'out Styles<'a>,
        content: &'a Node,
        side_styles: Option<&'a Node>,
        out: &'out mut TextBuilder,
    ) -> Self {
        let mut indices = HashMap::new();
        for root in [Some(content), side_styles].into_iter().flatten() {
            for (index, node) in root.descendants().filter(|n| paragraph(n)).enumerate() {
                if node.is(Ns::OdfText, "h") {
                    indices.insert(std::ptr::from_ref(node), index as u32);
                }
            }
        }
        Self {
            styles,
            out,
            lists: Lists::default(),
            slide: None,
            indices,
            entry: CONTENT,
            notes: Vec::new(),
            in_note: false,
        }
    }

    pub(super) fn blocks(&mut self, root: &'a Node) -> Result<()> {
        for child in root.elements() {
            if self.out.is_full() {
                break;
            }
            self.block(child)?;
        }
        Ok(())
    }

    pub(super) fn block(&mut self, node: &'a Node) -> Result<()> {
        match (node.ns, node.name.as_str()) {
            (Ns::OdfText, "p" | "h") => self.paragraph(node, Line::new(self.out.remaining()))?,
            (Ns::OdfText, "list") => self.list(node)?,
            (Ns::OdfText, name) if text_group(name) => self.blocks(node)?,
            (Ns::OdfTable, "table") => self.table(node)?,
            (Ns::OdfDraw, "frame") => {
                let mut line = Line::new(self.out.remaining());
                self.frame_caption(node, &mut line);
                if !line.text().is_empty() || line.is_cut() {
                    line.emit(self.out);
                }
                self.draw_body(node)?;
            }
            // A drawn shape, a group or a link around one can hold text.
            (Ns::OdfDraw, _) => self.draw_body(node)?,
            (Ns::OdfOffice, "annotation") => {
                let mut line = Line::new(self.out.remaining());
                self.comment(node, &mut line)?;
                line.emit(self.out);
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn paragraph(&mut self, node: &'a Node, mut line: Line) -> Result<()> {
        let mut text = Line::new(line.remaining());
        self.inline(node, &mut text)?;
        self.heading(node, &text, &mut line);
        line.append(&text);
        line.emit(self.out);
        Ok(())
    }

    pub(super) fn heading(&mut self, node: &'a Node, text: &Line, line: &mut Line) {
        let label = text.text().trim();
        if label.is_empty() || self.slide.is_some() {
            return;
        }
        if let Some(&index) = self.indices.get(&std::ptr::from_ref(node)) {
            let level = node
                .attr(Ns::OdfText, "outline-level")
                .and_then(|n| n.parse::<u8>().ok())
                .unwrap_or(1)
                .max(1);
            self.out.begin(
                PartKind::Heading,
                label,
                None,
                level,
                Locator::Paragraph {
                    entry: self.entry.into(),
                    index,
                },
            );
            line.push(&"#".repeat(usize::from(level.min(6))));
            line.push(" ");
        }
    }

    pub(super) fn inline(&mut self, node: &'a Node, line: &mut Line) -> Result<()> {
        for content in &node.content {
            if line.is_cut() {
                break;
            }
            match content {
                Content::Text(text) => push_xml_text(line, text),
                Content::Element(child) => self.inline_element(child, line)?,
            }
        }
        Ok(())
    }

    pub(super) fn inline_element(&mut self, node: &'a Node, line: &mut Line) -> Result<()> {
        match (node.ns, node.name.as_str()) {
            (Ns::OdfText, "s") => spaces(line, node.attr(Ns::OdfText, "c")),
            (Ns::OdfText, "tab") => line.push("\t"),
            (Ns::OdfText, "line-break") => line.push("<br>"),
            (Ns::OdfText, "a") => self.link(node, line)?,
            (Ns::OdfText, "hidden-text") => {
                if let Some(value) = node.attr(Ns::OdfText, "string-value") {
                    line.push(value);
                } else {
                    self.inline(node, line)?;
                }
            }
            (Ns::OdfText, "conditional-text") => {
                let mut stored = Line::new(line.remaining());
                self.inline(node, &mut stored)?;
                // Prefer the cached display text; do not evaluate conditions.
                if stored.is_cut() || !stored.text().trim().is_empty() {
                    line.append(&stored);
                } else {
                    let mut branches = ["string-value-if-true", "string-value-if-false"];
                    if matches!(node.attr(Ns::OdfText, "current-value"), Some("0" | "false")) {
                        branches.swap(0, 1);
                    }
                    if let Some(value) = branches.iter().find_map(|attr| {
                        node.attr(Ns::OdfText, attr)
                            .filter(|value| !value.is_empty())
                    }) {
                        line.push(value);
                    }
                }
            }
            (Ns::OdfText, "note") => {
                if !self.in_note {
                    if let Some(body) = node.child(Ns::OdfText, "note-body") {
                        self.notes.push(body);
                        line.push(&format!("[^{}]", self.notes.len()));
                    }
                }
            }
            (
                Ns::OdfText,
                "tracked-changes" | "change" | "change-start" | "change-end" | "hidden-paragraph",
            ) => {}
            (Ns::OdfText, _) => self.inline(node, line)?,
            (Ns::OdfOffice, "annotation") => self.comment(node, line)?,
            (Ns::OdfDraw, "frame") => {
                self.frame_caption(node, line);
                if let Some(text_box) = node.child(Ns::OdfDraw, "text-box") {
                    line.push(" ");
                    self.blocks_in_line(text_box, line)?;
                }
            }
            (Ns::OdfDraw, "a" | "g") => {
                for child in node.elements() {
                    self.inline_element(child, line)?;
                }
            }
            (Ns::OdfDraw, _) => {
                let mut text = Line::new(line.remaining());
                self.blocks_in_line(node, &mut text)?;
                if text.is_cut() || !text.text().is_empty() {
                    line.push(" ");
                    line.append(&text);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn link(&mut self, node: &'a Node, line: &mut Line) -> Result<()> {
        let href = node
            .attr(Ns::XLink, "href")
            .filter(|url| safe_url(url) || url.starts_with('#'));
        let Some(href) = href else {
            return self.inline(node, line);
        };
        let mut label = Line::new(line.remaining());
        self.inline(node, &mut label)?;
        if label.is_cut() || label.text().is_empty() {
            line.append(&label);
        } else {
            line.push("[");
            line.escape_into(&label, |ch| match ch {
                '[' => Some("\\["),
                ']' => Some("\\]"),
                '\\' => Some("\\\\"),
                _ => None,
            });
            line.push("](");
            write_url(line, href);
            line.push(")");
        }
        Ok(())
    }

    fn comment(&mut self, node: &'a Node, line: &mut Line) -> Result<()> {
        if !line.text().is_empty() && !line.text().ends_with(char::is_whitespace) {
            line.push(" ");
        }
        let author = node.child(Ns::Dc, "creator").map(Node::text);
        line.push("[comment, ");
        line.push(
            author
                .as_deref()
                .filter(|author| !author.is_empty())
                .unwrap_or("unknown"),
        );
        line.push(": ");
        self.blocks_in_line(node, line)?;
        line.push("]");
        Ok(())
    }

    fn frame_caption(&mut self, node: &Node, line: &mut Line) {
        let kind = if node.child(Ns::OdfDraw, "image").is_some() {
            self.out.gap(
                GapKind::Picture,
                self.slide.map(|n| format!("slide {n}")),
                1,
            );
            "picture"
        } else if node.child(Ns::OdfDraw, "object").is_some()
            || node.child(Ns::OdfDraw, "object-ole").is_some()
        {
            self.out.gap(
                GapKind::EmbeddedObject,
                self.slide.map(|n| format!("slide {n}")),
                1,
            );
            "frame"
        } else if self.slide.is_some() {
            // Text shapes on slides are read as body text, not as frame labels.
            return;
        } else {
            "frame"
        };
        let description = node
            .child(Ns::OdfSvg, "desc")
            .or_else(|| node.child(Ns::OdfSvg, "title"))
            .map(Node::text);
        let name = description
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| node.attr(Ns::OdfDraw, "name"));
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            line.push("[");
            line.push(kind);
            line.push(": ");
            line.push(name);
            line.push("]");
        }
    }

    pub(super) fn draw_body(&mut self, shape: &'a Node) -> Result<()> {
        for node in shape.elements() {
            if self.out.is_full() {
                break;
            }
            if node.is(Ns::OdfDraw, "text-box") {
                self.blocks(node)?;
            } else {
                self.block(node)?;
            }
        }
        Ok(())
    }

    pub(super) fn headers_and_footers(&mut self, styles: &'a Node) -> Result<()> {
        let Some(masters) = styles.child(Ns::OdfOffice, "master-styles") else {
            return Ok(());
        };
        self.entry = STYLES;
        for master in masters.children(Ns::OdfStyle, "master-page") {
            for node in master.elements().filter(|n| n.ns == Ns::OdfStyle) {
                if self.out.is_full() {
                    break;
                }
                let label = match node.name.as_str() {
                    "header" | "header-left" | "header-first" => "Header:",
                    "footer" | "footer-left" | "footer-first" => "Footer:",
                    _ => continue,
                };
                self.out.space();
                self.out.line(label);
                self.blocks(node)?;
            }
        }
        self.entry = CONTENT;
        Ok(())
    }

    pub(super) fn notes(&mut self) -> Result<()> {
        if self.notes.is_empty() {
            return Ok(());
        }
        self.out.space();
        self.in_note = true;
        for (index, note) in std::mem::take(&mut self.notes).into_iter().enumerate() {
            if self.out.is_full() {
                break;
            }
            let mut line = Line::new(self.out.remaining());
            line.push(&format!("[^{}]: ", index + 1));
            self.blocks_in_line(note, &mut line)?;
            line.emit(self.out);
        }
        Ok(())
    }
}

/// Elements that only hold other blocks. An index stands in a wrapper of its
/// own, beside a `…-source` element with the layout of its entries.
pub(super) fn text_group(name: &str) -> bool {
    matches!(
        name,
        "section"
            | "numbered-paragraph"
            | "table-of-content"
            | "illustration-index"
            | "table-index"
            | "object-index"
            | "user-index"
            | "alphabetical-index"
            | "bibliography"
            | "index-body"
            | "index-title"
    )
}

fn spaces(line: &mut Line, count: Option<&str>) {
    const SPACES: &str = "                                                                ";
    let mut count = count.and_then(|n| n.parse::<u64>().ok()).unwrap_or(1);
    // A repeat may be much larger than the text budget; stop at Line's limit.
    while count != 0 && !line.is_cut() {
        let batch = count.min(SPACES.len() as u64);
        line.push(&SPACES[..batch as usize]);
        count -= batch;
    }
}

fn push_xml_text(line: &mut Line, text: &str) {
    // Real tabs and hard breaks are encoded by elements, not by XML formatting.
    if text.contains(['\n', '\r', '\t']) {
        line.push(&text.replace(['\n', '\r', '\t'], " "));
    } else {
        line.push(text);
    }
}
