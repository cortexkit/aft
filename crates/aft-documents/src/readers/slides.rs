use std::collections::{HashMap, HashSet};

use crate::package::{damaged, Line, Node, Ns, Package, Result, Tree, UnreadParts};
use crate::{DocumentText, Format, GapKind, Limits, Locator, PartKind, TextBuilder};

const PRESENTATION_TYPES: &[&str] = &[
    "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
    "application/vnd.openxmlformats-officedocument.presentationml.slideshow.main+xml",
    "application/vnd.ms-powerpoint.presentation.macroEnabled.main+xml",
    "application/vnd.ms-powerpoint.slideshow.macroEnabled.main+xml",
];

pub fn read(bytes: &[u8], limits: &Limits) -> Result<DocumentText> {
    let mut package = Package::open(bytes, limits)?;
    let mut unread = UnreadParts::default();
    let (main, title) = package.office_main(PRESENTATION_TYPES, &mut unread)?;
    let presentation = package.xml(&main)?;
    let rels = unread
        .recover("presentation relationships", package.relationships(&main))?
        .unwrap_or_default();
    if !presentation.is(Ns::Presentation, "presentation") {
        return Err(damaged("invalid presentation part"));
    }
    let mut seen = HashSet::new();
    let mut out = TextBuilder::new(limits.text_bytes);
    let mut layouts = HashMap::new();
    if let Some(list) = presentation.child(Ns::Presentation, "sldIdLst") {
        for (index, item) in list.children(Ns::Presentation, "sldId").enumerate() {
            if out.is_full() {
                break;
            }
            let place = format!("slide {}", index + 1);
            let part = (|| {
                let entry = rels.entry(item.required(Ns::Rel, "id")?, "slide")?;
                if !seen.insert(entry) || entry == main {
                    return Err(damaged("repeated slide part"));
                }
                let slide = typed_part(&mut package, entry, "slide", "sld")?;
                Ok((entry, slide))
            })();
            let Some((entry, slide)) = unread.recover(&place, part)? else {
                continue;
            };
            let slide_rels = unread
                .recover(
                    &format!("{place} relationships"),
                    package.relationships(entry),
                )?
                .unwrap_or_default();
            let layout = match unread
                .recover("layout", slide_rels.one("slideLayout"))?
                .flatten()
            {
                Some(layout) => {
                    if !layouts.contains_key(layout) {
                        layouts.insert(
                            layout.to_owned(),
                            unread.recover("layout", read_layout(&mut package, layout))?,
                        );
                    }
                    layouts.get(layout).and_then(Option::as_ref)
                }
                None => None,
            };
            let label = render_slide(
                &slide,
                entry,
                index as u32 + 1,
                layout,
                limits.text_bytes,
                &mut out,
            );
            if !out.is_full() {
                let notes = slide_rels.one("notesSlide").and_then(|entry| {
                    entry
                        .map(|entry| typed_part(&mut package, entry, "notesSlide", "notes"))
                        .transpose()
                });
                if let Some(notes) = unread.recover("speaker notes", notes)?.flatten() {
                    let shapes = shapes(&notes, None);
                    if shapes.iter().any(is_note) {
                        out.line("Notes:");
                        for note in shapes.iter().filter(|shape| is_note(shape)) {
                            render_shape(note.node, &label, limits.text_bytes, &mut out);
                        }
                    }
                }
            }
        }
    }
    unread.emit(&mut out);
    Ok(out.finish(Format::PowerPoint, title))
}

fn is_note(shape: &Shape<'_>) -> bool {
    !matches!(shape.role, "hdr" | "ftr" | "dt" | "sldNum" | "sldImg")
        && shape.node.child(Ns::Presentation, "txBody").is_some()
}

fn render_slide(
    slide: &Node,
    entry: &str,
    number: u32,
    layout: Option<&Layout>,
    limit: usize,
    out: &mut TextBuilder,
) -> String {
    let shapes = shapes(slide, layout);
    let label = format!("slide {number}");
    let mut title_line = Line::new(limit);
    let title = shapes
        .first()
        .filter(|shape| is_title(shape.role))
        .and_then(|shape| shape.node.child(Ns::Presentation, "txBody"));
    if let Some(title) = title {
        let mut first = true;
        for node in title.children(Ns::Drawing, "p") {
            let line = paragraph(node, limit);
            if !line.text().trim().is_empty() || line.is_cut() {
                if !first {
                    title_line.push(" / ");
                }
                title_line.append(&line);
                first = false;
            }
        }
    }
    let hidden = matches!(slide.attr(Ns::None, "show"), Some("0" | "false"));
    let locator = Locator::Slide {
        number,
        entry: entry.to_owned(),
    };
    out.begin(
        PartKind::Slide,
        &label,
        hidden.then_some("hidden"),
        1,
        locator.clone(),
    );
    if !title_line.text().is_empty() {
        out.begin(PartKind::Heading, title_line.text(), None, 1, locator);
        out.line(&format!("# {}", title_line.text()));
    }
    if title_line.is_cut() {
        out.cut();
    }
    for shape in shapes.iter().skip(usize::from(title.is_some())) {
        if out.is_full() {
            break;
        }
        if shape.role != "sldNum" {
            render_shape(shape.node, &label, limit, out);
        }
    }
    if slide.child(Ns::Presentation, "timing").is_some() {
        out.gap(GapKind::Animation, Some(label.clone()), 1);
    }
    label
}

type Layout = HashMap<u32, (String, Option<(f64, f64)>)>;

fn read_layout(package: &mut Package<'_>, entry: &str) -> Result<Layout> {
    let root = typed_part(package, entry, "slideLayout", "sldLayout")?;
    let mut result = HashMap::new();
    if let Some(tree) = shape_tree(&root) {
        for node in tree.elements() {
            if let Some(ph) = placeholder(node) {
                result.insert(
                    placeholder_index(ph),
                    (
                        ph.attr(Ns::None, "type").unwrap_or("obj").to_owned(),
                        position(node),
                    ),
                );
            }
        }
    }
    Ok(result)
}

fn typed_part(package: &mut Package<'_>, entry: &str, kind: &str, tag: &str) -> Result<Tree> {
    let root = package.typed_xml(
        entry,
        &format!("application/vnd.openxmlformats-officedocument.presentationml.{kind}+xml"),
    )?;
    if root.is(Ns::Presentation, tag) {
        Ok(root)
    } else {
        Err(damaged("invalid presentation side part"))
    }
}

struct Shape<'a> {
    node: &'a Node,
    role: &'a str,
    x: f64,
    y: f64,
}

fn shapes<'a>(root: &'a Node, layout: Option<&'a Layout>) -> Vec<Shape<'a>> {
    let mut shapes = Vec::new();
    if let Some(tree) = shape_tree(root) {
        collect_shapes(tree, layout, Transform::IDENTITY, &mut shapes);
        shapes.sort_by(|a, b| {
            is_title(b.role)
                .cmp(&is_title(a.role))
                .then_with(|| a.y.total_cmp(&b.y))
                .then_with(|| a.x.total_cmp(&b.x))
        });
    }
    shapes
}

fn shape_tree(root: &Node) -> Option<&Node> {
    root.child(Ns::Presentation, "cSld")?
        .child(Ns::Presentation, "spTree")
}

fn collect_shapes<'a>(
    tree: &'a Node,
    layout: Option<&'a Layout>,
    transform: Transform,
    out: &mut Vec<Shape<'a>>,
) {
    for node in tree.elements() {
        if node.is(Ns::Presentation, "grpSp") {
            collect_shapes(node, layout, transform.group(node), out);
        } else if node.ns == Ns::Presentation
            && matches!(node.name.as_str(), "sp" | "pic" | "graphicFrame" | "cxnSp")
        {
            let ph = placeholder(node);
            let inherited = ph.and_then(|ph| layout?.get(&placeholder_index(ph)));
            let role = ph
                .and_then(|ph| ph.attr(Ns::None, "type"))
                .or_else(|| inherited.map(|(role, _)| role.as_str()))
                .unwrap_or_default();
            let point = position(node).or_else(|| inherited.and_then(|(_, point)| *point));
            let (x, y) = point
                .map(|point| transform.point(point))
                .unwrap_or((f64::INFINITY, f64::INFINITY));
            out.push(Shape { node, role, x, y });
        } else if node.is(Ns::Mc, "AlternateContent") {
            if let Some(branch) = node
                .child(Ns::Mc, "Choice")
                .or_else(|| node.child(Ns::Mc, "Fallback"))
            {
                collect_shapes(branch, layout, transform, out);
            }
        }
    }
}

fn placeholder(node: &Node) -> Option<&Node> {
    node.elements()
        .find_map(|nv| nv.child(Ns::Presentation, "nvPr"))?
        .child(Ns::Presentation, "ph")
}

fn placeholder_index(node: &Node) -> u32 {
    node.attr(Ns::None, "idx")
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

fn is_title(role: &str) -> bool {
    matches!(role, "title" | "ctrTitle")
}

fn position(node: &Node) -> Option<(f64, f64)> {
    let xfrm = node.child(Ns::Presentation, "xfrm").or_else(|| {
        node.child(Ns::Presentation, "spPr")?
            .child(Ns::Drawing, "xfrm")
    })?;
    pair(xfrm.child(Ns::Drawing, "off")?, "x", "y")
}

fn pair(node: &Node, x: &str, y: &str) -> Option<(f64, f64)> {
    Some((
        node.attr(Ns::None, x)?.parse::<i64>().ok()? as f64,
        node.attr(Ns::None, y)?.parse::<i64>().ok()? as f64,
    ))
}

#[derive(Clone, Copy)]
struct Transform {
    x: f64,
    y: f64,
    sx: f64,
    sy: f64,
}

impl Transform {
    const IDENTITY: Self = Self {
        x: 0.0,
        y: 0.0,
        sx: 1.0,
        sy: 1.0,
    };

    fn point(self, (x, y): (f64, f64)) -> (f64, f64) {
        (self.x + x * self.sx, self.y + y * self.sy)
    }

    fn group(self, node: &Node) -> Self {
        let Some(xfrm) = node
            .child(Ns::Presentation, "grpSpPr")
            .and_then(|n| n.child(Ns::Drawing, "xfrm"))
        else {
            return self;
        };
        let pair_of = |name, x, y| {
            xfrm.child(Ns::Drawing, name)
                .and_then(|node| pair(node, x, y))
        };
        let (x, y) = pair_of("off", "x", "y").unwrap_or_default();
        let (cx, cy) = pair_of("chOff", "x", "y").unwrap_or_default();
        let (ext_x, ext_y) = pair_of("ext", "cx", "cy").unwrap_or((1.0, 1.0));
        let (ch_x, ch_y) = pair_of("chExt", "cx", "cy").unwrap_or((1.0, 1.0));
        let scale = |extent: f64, child: f64| {
            if extent > 0.0 && child > 0.0 {
                extent / child
            } else {
                1.0
            }
        };
        let (sx, sy) = (scale(ext_x, ch_x), scale(ext_y, ch_y));
        let (x, y) = self.point((x - cx * sx, y - cy * sy));
        Self {
            x,
            y,
            sx: self.sx * sx,
            sy: self.sy * sy,
        }
    }
}

fn render_shape(node: &Node, place: &str, limit: usize, out: &mut TextBuilder) {
    if let Some(body) = node.child(Ns::Presentation, "txBody") {
        for p in body.children(Ns::Drawing, "p") {
            let line = paragraph(p, limit);
            if line.text().trim().is_empty() && !line.is_cut() {
                continue;
            }
            if !line.emit(out) {
                break;
            }
        }
    } else if node.is(Ns::Presentation, "pic") {
        picture_or_chart(node, place, "picture", GapKind::Picture, limit, out);
    } else if let Some(data) = node
        .child(Ns::Drawing, "graphic")
        .and_then(|n| n.child(Ns::Drawing, "graphicData"))
    {
        if let Some(table) = data.child(Ns::Drawing, "tbl") {
            render_table(table, limit, out);
        } else if data.child(Ns::Chart, "chart").is_some() {
            picture_or_chart(node, place, "chart", GapKind::Chart, limit, out);
        } else if data.descendant(Ns::Presentation, "oleObj").is_some() {
            out.gap(GapKind::EmbeddedObject, Some(place.to_owned()), 1);
        }
    }
}

fn picture_or_chart(
    node: &Node,
    place: &str,
    kind: &str,
    gap: GapKind,
    limit: usize,
    out: &mut TextBuilder,
) {
    out.gap(gap, Some(place.to_owned()), 1);
    let alt = node
        .elements()
        .find_map(|nv| nv.child(Ns::Presentation, "cNvPr"))
        .and_then(|props| {
            props
                .attr(Ns::None, "descr")
                .filter(|alt| !alt.is_empty())
                .or_else(|| props.attr(Ns::None, "title"))
        });
    if let Some(alt) = alt.filter(|alt| !alt.is_empty()) {
        let mut line = Line::new(limit);
        line.push("[");
        line.push(kind);
        line.push(": ");
        line.push(alt);
        line.push("]");
        line.emit(out);
    }
}

fn paragraph(node: &Node, limit: usize) -> Line {
    let mut out = Line::new(limit);
    for run in node.elements() {
        if run.is(Ns::Drawing, "br") {
            out.push("<br>");
        } else if matches!(run.name.as_str(), "r" | "fld") && run.ns == Ns::Drawing {
            if let Some(text) = run.child(Ns::Drawing, "t") {
                out.push(&text.text());
            }
        }
    }
    out
}

fn render_table(table: &Node, limit: usize, out: &mut TextBuilder) {
    for (index, row) in table.children(Ns::Drawing, "tr").enumerate() {
        let mut line = Line::new(limit);
        line.push("|");
        for cell in row.children(Ns::Drawing, "tc") {
            line.push(" ");
            let merged = ["hMerge", "vMerge"]
                .iter()
                .any(|name| matches!(cell.attr(Ns::None, name), Some("1" | "true")));
            if let Some(text) = cell.child(Ns::Drawing, "txBody").filter(|_| !merged) {
                for (i, p) in text.children(Ns::Drawing, "p").enumerate() {
                    if i != 0 {
                        line.push("<br>");
                    }
                    line.push_cell(&paragraph(p, limit));
                }
            }
            line.push(" |");
        }
        if !line.emit(out) {
            break;
        }
        if index == 0 {
            let mut separator = Line::new(limit);
            separator.push("|");
            for _ in row.children(Ns::Drawing, "tc") {
                separator.push(" --- |");
            }
            separator.emit(out);
        }
    }
}
