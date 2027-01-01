mod markdown;

use std::collections::{HashMap, HashSet};

use crate::package::{damaged, resolve, Node, Ns, Package, PathBudget, Result, Tree, UnreadParts};
use crate::{DocumentError, DocumentText, Format, GapKind, Limits, Locator, PartKind, TextBuilder};

struct Item<'a> {
    entry: Option<String>,
    media: &'a str,
    properties: &'a str,
    fallback: Option<&'a str>,
}

pub fn read(bytes: &[u8], limits: &Limits) -> Result<DocumentText> {
    let mut package = Package::open(bytes, limits)?;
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
    let mut unread = UnreadParts::default();
    unread.recover(
        "encryption metadata",
        check_encryption(&mut package, &manifest),
    )?;
    let spine = book
        .child(Ns::Opf, "spine")
        .ok_or_else(|| damaged("missing EPUB spine"))?;
    let labels = chapter_labels(&mut package, &manifest, spine, &mut unread)?;
    let title = book
        .child(Ns::Opf, "metadata")
        .and_then(|meta| meta.child(Ns::Dc, "title"))
        .map(Node::text);
    let mut out = TextBuilder::new(limits.text_bytes);
    let mut seen = HashSet::new();
    let mut rendered_fallbacks = HashSet::new();
    for (index, item) in spine.children(Ns::Opf, "itemref").enumerate() {
        if out.is_full() {
            break;
        }
        let place = format!("chapter {}", index + 1);
        let part = (|| {
            let id = item.required(Ns::None, "idref")?;
            let original = manifest.get(id).and_then(|item| item.entry.as_deref());
            if original.is_some_and(|entry| !seen.insert(entry) || entry == opf) {
                return Err(damaged("repeated EPUB spine part"));
            }
            let chapter = chapter(&mut package, &manifest, id, &opf, &mut rendered_fallbacks)?;
            Ok((original, chapter))
        })();
        let Some((original, chapter)) = unread.recover(&place, part)? else {
            continue;
        };
        let body = chapter
            .root
            .as_deref()
            .map(|root| root.child(Ns::Html, "body").unwrap_or(root));
        let heading = body
            .and_then(|body| {
                body.descendants()
                    .find(|node| markdown::heading(node).is_some())
            })
            .map(|node| markdown::label(node, limits.text_bytes.min(4096)))
            .filter(|label| !label.is_empty());
        let navigation_label = labels.get(original.unwrap_or(chapter.entry));
        let label = navigation_label
            .cloned()
            .or_else(|| heading.clone())
            .unwrap_or(place);
        out.begin(
            PartKind::Chapter,
            &label,
            None,
            1,
            Locator::Chapter {
                entry: chapter.entry.to_owned(),
            },
        );
        if navigation_label.is_some() && navigation_label != heading.as_ref() {
            out.mark_chapter_label_searchable();
        }
        let pictures = body.map_or(0, |body| {
            markdown::render(body, &label, limits.text_bytes, &mut out)
        });
        if chapter.bitmap && pictures == 0 {
            out.gap(GapKind::Picture, Some(label), 1);
        }
    }
    unread.emit(&mut out);
    Ok(out.finish(Format::Epub, title))
}

struct Chapter<'a> {
    entry: &'a str,
    root: Option<Tree>,
    bitmap: bool,
}

fn chapter<'a>(
    package: &mut Package<'_>,
    manifest: &'a HashMap<&'a str, Item<'a>>,
    mut id: &'a str,
    opf: &str,
    rendered_fallbacks: &mut HashSet<&'a str>,
) -> Result<Chapter<'a>> {
    let mut seen = HashSet::new();
    let mut bitmap = None;
    let picture = |entry| Chapter {
        entry,
        root: None,
        bitmap: true,
    };
    loop {
        if !seen.insert(id) {
            return Err(damaged("cyclic EPUB fallback chain"));
        }
        let item = manifest
            .get(id)
            .ok_or_else(|| damaged("missing EPUB spine item"))?;
        if let Some(entry) = item.entry.as_deref().filter(|entry| *entry != opf) {
            if matches!(item.media, "application/xhtml+xml" | "image/svg+xml") {
                if let Some(bitmap) = bitmap {
                    // Fixed-layout books can point every bitmap at the same
                    // fallback TOC. It is not the text of any of those pages.
                    if is_navigation(item) || rendered_fallbacks.contains(entry) {
                        return Ok(picture(bitmap));
                    }
                }
                let root = package.xml(entry)?;
                if (item.media == "application/xhtml+xml"
                    && root.is(Ns::Html, "html")
                    && root.child(Ns::Html, "body").is_some())
                    || (item.media == "image/svg+xml" && root.is(Ns::Svg, "svg"))
                {
                    if bitmap.is_some() {
                        rendered_fallbacks.insert(entry);
                    }
                    return Ok(Chapter {
                        entry: bitmap.unwrap_or(entry),
                        root: Some(root),
                        bitmap: bitmap.is_some(),
                    });
                }
                return Err(damaged("invalid EPUB content part"));
            }
            if matches!(
                item.media,
                "image/jpeg" | "image/png" | "image/gif" | "image/webp" | "image/avif"
            ) && package.has(entry)
            {
                bitmap = bitmap.or(Some(entry));
            }
        }
        match (item.fallback, bitmap) {
            (Some(fallback), _) => id = fallback,
            (None, Some(bitmap)) => return Ok(picture(bitmap)),
            (None, None) => return Err(damaged("invalid or external EPUB spine item")),
        }
    }
}

fn is_navigation(item: &Item<'_>) -> bool {
    item.properties
        .split_ascii_whitespace()
        .any(|property| property == "nav")
}

fn read_manifest<'a>(book: &'a Node, opf: &str) -> Result<HashMap<&'a str, Item<'a>>> {
    let manifest = book
        .child(Ns::Opf, "manifest")
        .ok_or_else(|| damaged("missing EPUB manifest"))?;
    let mut result = HashMap::new();
    let mut paths = PathBudget::default();
    for item in manifest.children(Ns::Opf, "item") {
        let id = item.required(Ns::None, "id")?;
        let entry = match item.attr(Ns::None, "href").filter(|href| !remote(href)) {
            Some(href) => match paths.resolve(opf, href) {
                Ok(entry) => Some(entry),
                Err(DocumentError::Damaged { .. }) => None,
                Err(error) => return Err(error),
            },
            None => None,
        };
        let media = item.attr(Ns::None, "media-type").unwrap_or_default();
        let properties = item.attr(Ns::None, "properties").unwrap_or_default();
        let fallback = item.attr(Ns::None, "fallback");
        if result
            .insert(
                id,
                Item {
                    entry,
                    media,
                    properties,
                    fallback,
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
    unread: &mut UnreadParts,
) -> Result<HashMap<String, String>> {
    let mut labels = HashMap::new();
    let mut paths = PathBudget::default();
    if let Some(nav) = manifest
        .values()
        .filter(|item| is_navigation(item))
        .min_by_key(|item| item.entry.as_deref())
    {
        let nav = nav
            .entry
            .as_deref()
            .filter(|_| nav.media == "application/xhtml+xml")
            .ok_or_else(|| damaged("invalid EPUB navigation item"));
        unread.recover(
            "navigation",
            nav.and_then(|nav| navigation_labels(package, nav, &mut labels, &mut paths)),
        )?;
    }
    let ncx = if let Some(id) = spine.attr(Ns::None, "toc") {
        unread.recover(
            "NCX",
            manifest
                .get(id)
                .ok_or_else(|| damaged("missing EPUB NCX item")),
        )?
    } else {
        manifest
            .values()
            .filter(|item| item.media == "application/x-dtbncx+xml")
            .min_by_key(|item| item.entry.as_deref())
    };
    if let Some(ncx) = ncx {
        let ncx = ncx
            .entry
            .as_deref()
            .filter(|_| ncx.media == "application/x-dtbncx+xml")
            .ok_or_else(|| damaged("invalid EPUB NCX item"));
        unread.recover(
            "NCX",
            ncx.and_then(|ncx| ncx_labels(package, ncx, &mut labels, &mut paths)),
        )?;
    }
    Ok(labels)
}

fn navigation_labels(
    package: &mut Package<'_>,
    nav: &str,
    labels: &mut HashMap<String, String>,
    paths: &mut PathBudget,
) -> Result<()> {
    let root = package.xml(nav)?;
    if !root.is(Ns::Html, "html") {
        return Err(damaged("invalid EPUB navigation part"));
    }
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
                add_label(labels, paths, nav, href, markdown::label(link, 1024))?;
            }
        }
    }
    Ok(())
}

fn ncx_labels(
    package: &mut Package<'_>,
    ncx: &str,
    labels: &mut HashMap<String, String>,
    paths: &mut PathBudget,
) -> Result<()> {
    let root = package.xml(ncx)?;
    if !root.is(Ns::Ncx, "ncx") {
        return Err(damaged("invalid EPUB NCX part"));
    }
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
            add_label(labels, paths, ncx, href, markdown::label(name, 1024))?;
        }
    }
    Ok(())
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
