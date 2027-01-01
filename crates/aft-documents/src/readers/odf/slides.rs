use super::render::Render;
use super::{paragraph, CONTENT};
use crate::package::{Line, Node, Ns, Result};
use crate::{GapKind, Locator, PartKind};

pub(super) fn render<'a>(body: &'a Node, render: &mut Render<'a, '_>) -> Result<()> {
    for (index, page) in body.children(Ns::OdfDraw, "page").enumerate() {
        if render.out.is_full() {
            break;
        }
        let number = index as u32 + 1;
        render.slide = Some(number);
        let label = format!("slide {number}");
        let locator = Locator::Slide {
            number,
            entry: CONTENT.into(),
        };
        let style = page
            .attr(Ns::OdfDraw, "style-name")
            .and_then(|name| render.styles.pages.get(name));
        let visibility = page.attr(Ns::OdfPresentation, "visibility").or_else(|| {
            style.and_then(|properties| properties.attr(Ns::OdfPresentation, "visibility"))
        });
        render.out.begin(
            PartKind::Slide,
            &label,
            (visibility == Some("hidden")).then_some("hidden"),
            1,
            locator.clone(),
        );

        let mut shapes = Vec::new();
        collect(page, &mut shapes);
        sort(&mut shapes);
        let mut title = Line::new(render.out.remaining());
        let mut title_shape = None;
        for &shape in &shapes {
            if shape.attr(Ns::OdfPresentation, "class") != Some("title") {
                continue;
            }
            let text = shape.child(Ns::OdfDraw, "text-box").unwrap_or(shape);
            for p in text.elements().filter(|n| paragraph(n)) {
                let mut line = Line::new(title.remaining());
                render.inline(p, &mut line)?;
                if !line.text().trim().is_empty() || line.is_cut() {
                    if !title.text().is_empty() {
                        title.push(" / ");
                    }
                    title.append(&line);
                }
                if title.is_cut() {
                    break;
                }
            }
            if !title.text().trim().is_empty() || title.is_cut() {
                title_shape = Some(std::ptr::from_ref(shape));
                break;
            }
        }
        if title_shape.is_none() {
            if let Some(name) = page
                .attr(Ns::OdfDraw, "name")
                .filter(|name| authored_name(name))
            {
                title.push(name);
            }
        }
        if !title.text().trim().is_empty() {
            render
                .out
                .begin(PartKind::Heading, title.text().trim(), None, 1, locator);
            render.out.line(&format!("# {}", title.text().trim()));
        }
        if title.is_cut() {
            render.out.cut();
        }
        for shape in shapes {
            if render.out.is_full() {
                break;
            }
            if Some(std::ptr::from_ref(shape)) != title_shape {
                shape_body(shape, render)?;
            }
        }
        if let Some(notes) = page.child(Ns::OdfPresentation, "notes") {
            let mut shapes = Vec::new();
            collect(notes, &mut shapes);
            sort(&mut shapes);
            if !shapes.is_empty() && !render.out.is_full() {
                render.out.line("Notes:");
                for shape in shapes {
                    if render.out.is_full() {
                        break;
                    }
                    shape_body(shape, render)?;
                }
            }
        }
        if page.child(Ns::OdfPresentation, "animations").is_some() {
            render.out.gap(GapKind::Animation, Some(label), 1);
        }
    }
    Ok(())
}

fn authored_name(name: &str) -> bool {
    !name.trim().is_empty()
        && !["page", "Slide "].iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|n| n.is_ascii_digit())
            })
        })
}

fn shape_body<'a>(shape: &'a Node, render: &mut Render<'a, '_>) -> Result<()> {
    if shape.is(Ns::OdfDraw, "frame") {
        render.block(shape)
    } else {
        render.draw_body(shape)
    }
}

fn collect<'a>(parent: &'a Node, shapes: &mut Vec<&'a Node>) {
    for node in parent.elements() {
        if node.ns != Ns::OdfDraw {
            continue;
        }
        if node.name == "g" {
            collect(node, shapes);
        } else if !matches!(node.name.as_str(), "page-thumbnail" | "glue-point")
            && !matches!(
                node.attr(Ns::OdfPresentation, "class"),
                Some("page-number" | "date-time" | "footer" | "header")
            )
            && node.attr(Ns::OdfPresentation, "placeholder") != Some("true")
        {
            shapes.push(node);
        }
    }
}

fn sort(shapes: &mut [&Node]) {
    // XML order is the stacking order. Compare lengths in the same unit and
    // preserve that order for equal positions or positions that are not given.
    shapes.sort_by_cached_key(|node| (coordinate(node, "y"), coordinate(node, "x")));
}

fn coordinate(node: &Node, axis: &str) -> i64 {
    node.attr(Ns::OdfSvg, axis)
        .and_then(|raw| {
            let (number, factor) = match raw.get(raw.len().checked_sub(2)?..)? {
                "mm" => (raw.strip_suffix("mm")?, 1.0),
                "cm" => (raw.strip_suffix("cm")?, 10.0),
                "in" => (raw.strip_suffix("in")?, 25.4),
                "pt" => (raw.strip_suffix("pt")?, 25.4 / 72.0),
                "pc" => (raw.strip_suffix("pc")?, 25.4 / 6.0),
                _ => (raw, 1.0),
            };
            let micrometres = number.parse::<f64>().ok()? * factor * 1_000.0;
            micrometres.is_finite().then(|| micrometres.round() as i64)
        })
        .unwrap_or(if node.attr(Ns::OdfSvg, axis) == Some("0") {
            0
        } else {
            i64::MAX
        })
}
