use crate::package::{Content, Line, Node, Ns};
use crate::{GapKind, TextBuilder};

pub(super) fn heading(node: &Node) -> Option<usize> {
    if node.ns != Ns::Html {
        return None;
    }
    match node.name.as_str() {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

pub(super) fn label(node: &Node, limit: usize) -> String {
    let mut line = Inline::new(limit);
    line.keep_breaks = false;
    line.children(node, &mut 0);
    line.line.text().trim().to_owned()
}

pub(super) fn render(body: &Node, place: &str, limit: usize, out: &mut TextBuilder) -> u32 {
    let mut renderer = Render {
        out,
        limit,
        pictures: 0,
    };
    if body.ns == Ns::Svg {
        let mut line = Inline::new(limit);
        line.node(body, &mut renderer.pictures);
        renderer.flush(line);
    } else {
        renderer.blocks(body);
    }
    if renderer.pictures > 0 {
        renderer
            .out
            .gap(GapKind::Picture, Some(place.to_owned()), renderer.pictures);
    }
    renderer.pictures
}

struct Render<'a> {
    out: &'a mut TextBuilder,
    limit: usize,
    pictures: u32,
}

impl Render<'_> {
    fn flush(&mut self, line: Inline) {
        if !line.line.text().is_empty() || line.line.is_cut() {
            line.line.emit(self.out);
        }
    }

    fn blocks(&mut self, node: &Node) {
        let mut line = Inline::new(self.limit);
        for item in &node.content {
            if self.out.is_full() {
                break;
            }
            if let Content::Element(child) = item {
                if child.ns == Ns::Html && is_block(&child.name) {
                    self.flush(std::mem::replace(&mut line, Inline::new(self.limit)));
                    self.block(child);
                    continue;
                }
            }
            line.content(item, &mut self.pictures);
        }
        self.flush(line);
    }

    fn block(&mut self, node: &Node) {
        if self.out.is_full() || skip(node) {
            return;
        }
        if let Some(level) = heading(node) {
            let mut line = Inline::new(self.limit);
            line.line.push(&"#".repeat(level));
            line.space = true;
            line.children(node, &mut self.pictures);
            self.flush(line);
        } else {
            match node.name.as_str() {
                "ul" | "ol" => self.list(node, 0),
                "table" => self.table(node),
                "p" | "pre" | "blockquote" => {
                    self.out.space();
                    self.blocks(node);
                    self.out.space();
                }
                "hr" => {
                    self.out.line("---");
                }
                _ => self.blocks(node),
            }
        }
    }

    fn list(&mut self, list: &Node, depth: usize) {
        let items = || list.children(Ns::Html, "li");
        let reversed = list.attr(Ns::None, "reversed").is_some();
        let mut ordinal = integer(list, "start").unwrap_or_else(|| {
            if reversed {
                items().count() as i64
            } else {
                1
            }
        });
        for item in items() {
            if self.out.is_full() {
                break;
            }
            ordinal = integer(item, "value").unwrap_or(ordinal);
            let ordered = list.name == "ol";
            let mut line = Inline::new(self.limit);
            line.line.push(&"    ".repeat(depth));
            if ordered {
                line.line.push(&format!("{ordinal}."));
            } else {
                line.line.push("-");
            }
            line.space = true;
            for content in &item.content {
                if let Content::Element(nested) = content {
                    if nested.ns == Ns::Html && matches!(nested.name.as_str(), "ol" | "ul") {
                        self.flush(std::mem::replace(&mut line, Inline::new(self.limit)));
                        self.list(nested, depth + 1);
                        continue;
                    }
                    if nested.is(Ns::Html, "p") {
                        line.children(nested, &mut self.pictures);
                        line.space = true;
                        continue;
                    }
                }
                line.content(content, &mut self.pictures);
            }
            self.flush(line);
            ordinal = ordinal.saturating_add(if reversed { -1 } else { 1 });
        }
    }

    fn table(&mut self, table: &Node) {
        self.out.space();
        let rows = table
            .elements()
            .flat_map(|node| {
                let section = node.ns == Ns::Html
                    && matches!(node.name.as_str(), "thead" | "tbody" | "tfoot");
                std::iter::once(node)
                    .filter(move |_| !section)
                    .chain(node.elements().filter(move |_| section))
            })
            .filter(|row| row.is(Ns::Html, "tr"));
        for (index, row) in rows.enumerate() {
            let mut line = Line::new(self.limit);
            let mut separator = Line::new(self.limit);
            line.push("|");
            separator.push("|");
            for cell in row
                .elements()
                .filter(|cell| cell.ns == Ns::Html && matches!(cell.name.as_str(), "td" | "th"))
            {
                let mut value = Inline::new(self.limit);
                value.children(cell, &mut self.pictures);
                line.push(" ");
                line.push_cell(&value.line);
                line.push(" |");
                separator.push(" --- |");
            }
            if !line.emit(self.out) || (index == 0 && !separator.emit(self.out)) {
                break;
            }
        }
        self.out.space();
    }
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "div"
            | "section"
            | "article"
            | "main"
            | "aside"
            | "nav"
            | "header"
            | "footer"
            | "ul"
            | "ol"
            | "table"
            | "pre"
            | "blockquote"
            | "hr"
            | "dl"
            | "dt"
            | "dd"
            | "figure"
            | "figcaption"
            | "address"
            | "details"
            | "summary"
    )
}

fn skip(node: &Node) -> bool {
    node.attr(Ns::None, "hidden").is_some()
        || node.attr(Ns::Epub, "type").is_some_and(|types| {
            types
                .split_ascii_whitespace()
                .any(|kind| matches!(kind, "pagebreak" | "page-list"))
        })
        || matches!(
            node.attr(Ns::None, "role"),
            Some("doc-pagebreak" | "doc-pagelist")
        )
}

fn integer(node: &Node, name: &str) -> Option<i64> {
    node.attr(Ns::None, name)?.parse().ok()
}

struct Inline {
    line: Line,
    space: bool,
    keep_breaks: bool,
}

impl Inline {
    fn new(limit: usize) -> Self {
        Self {
            line: Line::new(limit),
            space: false,
            keep_breaks: true,
        }
    }

    fn children(&mut self, node: &Node, pictures: &mut u32) {
        for item in &node.content {
            if self.line.is_cut() {
                break;
            }
            self.content(item, pictures);
        }
    }

    fn content(&mut self, item: &Content, pictures: &mut u32) {
        match item {
            Content::Text(value) => self.text(value),
            Content::Element(node) => self.node(node, pictures),
        }
    }

    fn pending_space(&mut self) {
        if self.space && !self.line.text().is_empty() {
            self.line.push(" ");
        }
        self.space = false;
    }

    fn text(&mut self, value: &str) {
        for ch in value.chars() {
            if ch.is_ascii_whitespace() {
                self.space = true;
            } else {
                self.pending_space();
                self.line.character(ch);
            }
            if self.line.is_cut() {
                break;
            }
        }
    }

    fn node(&mut self, node: &Node, pictures: &mut u32) {
        if skip(node) {
            return;
        }
        if node.is(Ns::Epub, "switch") {
            if let Some(fallback) = node.child(Ns::Epub, "default") {
                self.children(fallback, pictures);
            }
        } else if node.is(Ns::Svg, "svg") {
            let alt = node
                .child(Ns::Svg, "title")
                .or_else(|| node.child(Ns::Svg, "desc"))
                .map(Node::text);
            self.picture(alt.as_deref(), pictures);
        } else if node.ns == Ns::Html {
            match node.name.as_str() {
                "head" | "script" | "style" | "template" | "rp" => {}
                "br" if self.keep_breaks => {
                    self.line.push("<br>");
                    self.space = false;
                }
                "br" => self.space = true,
                "rt" => {
                    self.line.push(" (");
                    self.space = false;
                    self.children(node, pictures);
                    self.line.push(")");
                    self.space = false;
                }
                "img" => self.picture(node.attr(Ns::None, "alt"), pictures),
                // Inside a cell or a list item everything stays on one line,
                // but the words of two blocks don't run together.
                name if is_block(name) || matches!(name, "tr" | "td" | "th" | "li") => {
                    self.space = true;
                    self.children(node, pictures);
                    self.space = true;
                }
                _ => self.children(node, pictures),
            }
        } else {
            self.children(node, pictures);
        }
    }

    fn picture(&mut self, alt: Option<&str>, pictures: &mut u32) {
        *pictures += 1;
        if let Some(alt) = alt.map(str::trim).filter(|alt| !alt.is_empty()) {
            self.pending_space();
            self.line.push("[picture: ");
            self.text(alt);
            self.line.push("]");
        }
    }
}
