mod markdown;

use std::collections::{HashMap, HashSet};

use crate::package::{damaged, resolve, Node, Ns, Package, PathBudget, Result};
use crate::{DocumentError, DocumentText, Format, Limits, Locator, PartKind, TextBuilder};

struct Item<'a> {
    entry: Option<String>,
    media: &'a str,
    properties: &'a str,
}

pub fn read(bytes: &[u8], limits: &Limits) -> Result<DocumentText> {
    let mut package = Package::open(bytes, limits, false)?;
    let container = package.xml("META-INF/container.xml")?;
    let roots = container
        .child(Ns::Container, "rootfiles")
        .ok_or_else(|| damaged("missing EPUB rootfiles"))?;
    let root = roots
        .children(Ns::Container, "rootfile")
        .find(|root| root.attr(Ns::None, "media-type") == Some("application/oebps-package+xml"))
        .ok_or_else(|| damaged("missing EPUB package part"))?;
    let opf = resolve("", root.required(Ns::None, "full-path")?)?;
    let book = package.xml(&opf)?;
    if !book.is(Ns::Opf, "package") {
        return Err(damaged("invalid EPUB package part"));
    }
    let manifest = read_manifest(&book, &opf)?;
    check_encryption(&mut package, &manifest)?;
    let spine = book
        .child(Ns::Opf, "spine")
        .ok_or_else(|| damaged("missing EPUB spine"))?;
    let labels = chapter_labels(&mut package, &manifest, spine)?;
    let title = book
        .child(Ns::Opf, "metadata")
        .and_then(|meta| meta.child(Ns::Dc, "title"))
        .map(Node::text);
    let mut out = TextBuilder::new(limits.text_bytes);
    let mut seen = HashSet::new();
    for (index, item) in spine.children(Ns::Opf, "itemref").enumerate() {
        if out.is_full() {
            break;
        }
        let id = item.required(Ns::None, "idref")?;
        let entry = manifest
            .get(id)
            .and_then(|item| item.entry.as_deref())
            .ok_or_else(|| damaged("missing or external EPUB spine item"))?;
        if !seen.insert(entry) || entry == opf {
            return Err(damaged("repeated EPUB spine part"));
        }
        let root = package.xml(entry)?;
        let body = if root.is(Ns::Html, "html") {
            root.child(Ns::Html, "body")
                .ok_or_else(|| damaged("missing XHTML body"))?
        } else if root.is(Ns::Svg, "svg") {
            &root
        } else {
            return Err(damaged("invalid EPUB content part"));
        };
        let heading = body
            .descendants()
            .find(|node| markdown::heading(node).is_some());
        let label = labels
            .get(entry)
            .cloned()
            .or_else(|| {
                heading
                    .map(|node| markdown::label(node, limits.text_bytes.min(4096)))
                    .filter(|label| !label.is_empty())
            })
            .unwrap_or_else(|| format!("chapter {}", index + 1));
        out.begin(
            PartKind::Chapter,
            &label,
            None,
            1,
            Locator::Chapter {
                entry: entry.to_owned(),
            },
        );
        markdown::render(body, &label, limits.text_bytes, &mut out);
    }
    Ok(out.finish(Format::Epub, title))
}

fn read_manifest<'a>(book: &'a Node, opf: &str) -> Result<HashMap<&'a str, Item<'a>>> {
    let manifest = book
        .child(Ns::Opf, "manifest")
        .ok_or_else(|| damaged("missing EPUB manifest"))?;
    let mut result = HashMap::new();
    let mut paths = PathBudget::default();
    for item in manifest.children(Ns::Opf, "item") {
        let id = item.required(Ns::None, "id")?;
        let href = item.required(Ns::None, "href")?;
        let entry = if remote(href) {
            None
        } else {
            Some(paths.resolve(opf, href)?)
        };
        let media = item.required(Ns::None, "media-type")?;
        let properties = item.attr(Ns::None, "properties").unwrap_or_default();
        if result
            .insert(
                id,
                Item {
                    entry,
                    media,
                    properties,
                },
            )
            .is_some()
        {
            return Err(damaged("duplicate EPUB manifest id"));
        }
    }
    Ok(result)
}

fn remote(href: &str) -> bool {
    href.starts_with("//")
        || href
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|first| first.contains(':'))
}

fn check_encryption(package: &mut Package<'_>, manifest: &HashMap<&str, Item<'_>>) -> Result<()> {
    let name = "META-INF/encryption.xml";
    if !package.has(name) {
        return Ok(());
    }
    let root = package.xml(name)?;
    if !root.is(Ns::Container, "encryption") {
        return Err(damaged("invalid EPUB encryption part"));
    }
    let font = |media: &str| {
        media.starts_with("font/")
            || matches!(
                media,
                "application/vnd.ms-opentype"
                    | "application/font-sfnt"
                    | "application/font-woff"
                    | "application/x-font-ttf"
                    | "application/x-font-opentype"
                    | "application/vnd.ms-fontobject"
            )
    };
    let mut fonts = HashSet::new();
    let mut non_fonts = HashSet::new();
    for item in manifest.values() {
        if let Some(entry) = item.entry.as_deref() {
            if font(item.media) {
                fonts.insert(entry);
            } else {
                non_fonts.insert(entry);
            }
        }
    }
    for item in root
        .descendants()
        .filter(|item| item.is(Ns::Enc, "EncryptedData"))
    {
        let algorithm = item
            .child(Ns::Enc, "EncryptionMethod")
            .and_then(|method| method.attr(Ns::None, "Algorithm"));
        if !matches!(
            algorithm,
            Some("http://www.idpf.org/2008/embedding" | "http://ns.adobe.com/pdf/enc#RC")
        ) {
            return Err(DocumentError::Protected);
        }
        let path = item
            .child(Ns::Enc, "CipherData")
            .and_then(|data| data.child(Ns::Enc, "CipherReference"))
            .and_then(|reference| reference.attr(Ns::None, "URI"))
            .ok_or_else(|| damaged("missing EPUB encryption target"))?;
        // Encryption paths are package-root relative, unlike manifest links.
        let entry = resolve("", path)?;
        if !fonts.contains(entry.as_str()) || non_fonts.contains(entry.as_str()) {
            return Err(DocumentError::Protected);
        }
    }
    Ok(())
}

fn chapter_labels(
    package: &mut Package<'_>,
    manifest: &HashMap<&str, Item<'_>>,
    spine: &Node,
) -> Result<HashMap<String, String>> {
    let mut labels = HashMap::new();
    let mut paths = PathBudget::default();
    if let Some(nav) = manifest
        .values()
        .filter(|item| {
            item.properties
                .split_ascii_whitespace()
                .any(|property| property == "nav")
        })
        .filter_map(|item| item.entry.as_deref())
        .min()
    {
        let root = package.xml(nav)?;
        let toc = root.descendants().find(|node| {
            node.is(Ns::Html, "nav")
                && (node
                    .attr(Ns::Epub, "type")
                    .is_some_and(|types| types.split_ascii_whitespace().any(|kind| kind == "toc"))
                    || node.attr(Ns::None, "role") == Some("doc-toc"))
        });
        if let Some(toc) = toc {
            for link in toc.descendants().filter(|node| node.is(Ns::Html, "a")) {
                if let Some(href) = link.attr(Ns::None, "href") {
                    add_label(
                        &mut labels,
                        &mut paths,
                        nav,
                        href,
                        markdown::label(link, 1024),
                    )?;
                }
            }
        }
    }
    let ncx = spine
        .attr(Ns::None, "toc")
        .and_then(|id| manifest.get(id))
        .and_then(|item| item.entry.as_deref())
        .or_else(|| {
            manifest
                .values()
                .filter(|item| item.media == "application/x-dtbncx+xml")
                .filter_map(|item| item.entry.as_deref())
                .min()
        });
    if let Some(ncx) = ncx {
        let root = package.xml(ncx)?;
        for point in root
            .descendants()
            .filter(|node| node.is(Ns::Ncx, "navPoint"))
        {
            let href = point
                .child(Ns::Ncx, "content")
                .and_then(|item| item.attr(Ns::None, "src"));
            let name = point
                .child(Ns::Ncx, "navLabel")
                .and_then(|label| label.child(Ns::Ncx, "text"));
            if let (Some(href), Some(name)) = (href, name) {
                add_label(
                    &mut labels,
                    &mut paths,
                    ncx,
                    href,
                    markdown::label(name, 1024),
                )?;
            }
        }
    }
    Ok(labels)
}

fn add_label(
    labels: &mut HashMap<String, String>,
    paths: &mut PathBudget,
    source: &str,
    href: &str,
    label: String,
) -> Result<()> {
    if !label.is_empty() && !href.is_empty() && !remote(href) {
        labels.entry(paths.resolve(source, href)?).or_insert(label);
    }
    Ok(())
}
