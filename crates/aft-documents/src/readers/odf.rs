mod lists;
mod render;
mod slides;
mod table;

use std::collections::HashMap;

use crate::format::open_document_mimetype;
use crate::package::{damaged, Node, Ns, Package, Result, Tree, UnreadParts};
use crate::{DocumentError, DocumentText, Format, GapKind, Limits, TextBuilder};

use render::Render;

const CONTENT: &str = "content.xml";
const STYLES: &str = "styles.xml";
const MANIFEST: &str = "META-INF/manifest.xml";

pub(crate) fn read(format: Format, bytes: &[u8], limits: &Limits) -> Result<DocumentText> {
    let mut package = Package::open_odf(bytes, limits)?;
    if package.entry_size("mimetype")? > 64
        || open_document_mimetype(&package.part_bytes("mimetype")?) != Some(format)
    {
        return Err(damaged("invalid OpenDocument mimetype"));
    }
    let manifest = package.xml(MANIFEST)?;
    if !manifest.is(Ns::OdfManifest, "manifest") {
        return Err(damaged("invalid OpenDocument manifest"));
    }
    if manifest
        .children(Ns::OdfManifest, "file-entry")
        .any(|entry| entry.child(Ns::OdfManifest, "encryption-data").is_some())
    {
        return Err(DocumentError::Protected);
    }
    drop(manifest);
    let content = package.xml(CONTENT)?;
    let kind = if format == Format::OpenText {
        "text"
    } else {
        "presentation"
    };
    let body = content
        .is(Ns::OdfOffice, "document-content")
        .then(|| content.child(Ns::OdfOffice, "body"))
        .flatten()
        .and_then(|body| body.child(Ns::OdfOffice, kind))
        .ok_or_else(|| damaged("invalid OpenDocument body"))?;

    let mut unread = UnreadParts::default();
    let styles = optional(&mut package, &mut unread, STYLES, "document-styles")?;
    let title =
        optional(&mut package, &mut unread, "meta.xml", "document-meta")?.and_then(|meta| {
            Some(
                meta.child(Ns::OdfOffice, "meta")?
                    .child(Ns::Dc, "title")?
                    .text(),
            )
        });
    let style_index = Styles::new(&content, styles.as_deref());
    let mut out = TextBuilder::new(limits.text_bytes);
    let mut render = Render::new(&style_index, &content, styles.as_deref(), &mut out);
    if format == Format::OpenPresentation {
        slides::render(body, &mut render)?;
    } else {
        render.blocks(body)?;
        if let Some(styles) = styles.as_deref() {
            render.headers_and_footers(styles)?;
        }
        render.notes()?;
        let deleted = body
            .children(Ns::OdfText, "tracked-changes")
            .flat_map(|changes| changes.children(Ns::OdfText, "changed-region"))
            .filter(|change| change.child(Ns::OdfText, "deletion").is_some())
            .count();
        if deleted != 0 {
            out.gap(GapKind::DeletedText, None, deleted as u32);
        }
    }
    unread.emit(&mut out);
    Ok(out.finish(format, title))
}

fn optional(
    package: &mut Package<'_>,
    unread: &mut UnreadParts,
    entry: &str,
    root: &str,
) -> Result<Option<Tree>> {
    if !package.has(entry) {
        return Ok(None);
    }
    let result = package.xml(entry).and_then(|tree| {
        if tree.is(Ns::OdfOffice, root) {
            Ok(tree)
        } else {
            Err(damaged("invalid OpenDocument side part"))
        }
    });
    unread.recover(entry, result)
}

struct Styles<'a> {
    list_levels: HashMap<(&'a str, usize), &'a Node>,
    pages: HashMap<&'a str, &'a Node>,
}

impl<'a> Styles<'a> {
    fn new(content: &'a Node, styles: Option<&'a Node>) -> Self {
        let mut result = Self {
            list_levels: HashMap::new(),
            pages: HashMap::new(),
        };
        for root in styles.into_iter().chain([content]) {
            for group in root.elements().filter(|n| {
                n.is(Ns::OdfOffice, "styles") || n.is(Ns::OdfOffice, "automatic-styles")
            }) {
                for style in group.elements() {
                    let Some(name) = style.attr(Ns::OdfStyle, "name") else {
                        continue;
                    };
                    if style.is(Ns::OdfText, "list-style") {
                        for level in style.elements() {
                            if let Some(depth) = level
                                .attr(Ns::OdfText, "level")
                                .and_then(|n| n.parse::<usize>().ok()?.checked_sub(1))
                            {
                                result.list_levels.insert((name, depth), level);
                            }
                        }
                    } else if style.attr(Ns::OdfStyle, "family") == Some("drawing-page") {
                        if let Some(properties) =
                            style.child(Ns::OdfStyle, "drawing-page-properties")
                        {
                            result.pages.insert(name, properties);
                        }
                    }
                }
            }
        }
        result
    }
}

fn paragraph(node: &Node) -> bool {
    node.ns == Ns::OdfText && matches!(node.name.as_str(), "p" | "h")
}
