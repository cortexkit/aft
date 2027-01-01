//! Read-only access to the named parts of an Office or EPUB package.

mod render;
mod xml;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Cursor, Read};
use std::rc::Rc;

use zip::result::ZipError;
use zip::ZipArchive;

use crate::{DocumentError, GapKind, Limits, TextBuilder};

pub(crate) use render::{Line, Origin, Piece, RunKind};
pub(crate) use xml::{Content, Node, Ns, Positions, Span, Tree};

pub(crate) type Result<T> = std::result::Result<T, DocumentError>;
pub(crate) const MAX_PACKAGE_ENTRIES: usize = u16::MAX as usize;

pub(crate) fn damaged(what: &'static str) -> DocumentError {
    DocumentError::Damaged { what: what.into() }
}

#[derive(Default)]
pub(crate) struct UnreadParts {
    seen: HashSet<String>,
    order: Vec<String>,
}

impl UnreadParts {
    pub(crate) fn add(&mut self, place: &str) {
        if self.seen.insert(place.to_owned()) {
            self.order.push(place.to_owned());
        }
    }

    pub(crate) fn recover<T>(&mut self, place: &str, part: Result<T>) -> Result<Option<T>> {
        match part {
            Ok(value) => Ok(Some(value)),
            Err(DocumentError::Damaged { .. }) => {
                self.add(place);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn emit(self, out: &mut TextBuilder) {
        for place in self.order {
            out.gap(GapKind::UnreadPart, Some(place), 1);
        }
    }
}

pub(crate) struct Package<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    unpacked: u64,
    limit: u64,
    xml_remaining: Rc<Cell<usize>>,
    types: ContentTypes,
}

impl<'a> Package<'a> {
    pub(crate) fn open(bytes: &'a [u8], limits: &Limits) -> Result<Self> {
        Self::open_archive(bytes, limits, false)
    }

    pub(crate) fn open_odf(bytes: &'a [u8], limits: &Limits) -> Result<Self> {
        Self::open_archive(bytes, limits, true)
    }

    fn open_archive(bytes: &'a [u8], limits: &Limits, odf: bool) -> Result<Self> {
        if bytes.len() as u64 > limits.file_bytes {
            return Err(DocumentError::FileTooLarge {
                limit: limits.file_bytes,
            });
        }
        let zip = ZipArchive::new(Cursor::new(bytes)).map_err(zip_error)?;
        if odf && zip.has_duplicate_names() {
            return Err(damaged("duplicate OpenDocument package entry"));
        }
        if odf && zip.len() > MAX_PACKAGE_ENTRIES {
            return Err(DocumentError::ReaderEnded {
                what: "OpenDocument package entry limit reached".into(),
            });
        }
        let mut declared = 0u64;
        for index in 0..zip.len() {
            // Read the directory metadata, not each local header. A corrupt
            // local header in an optional part is handled when it is opened.
            let entry = zip.by_index_data(index).map_err(zip_error)?;
            if entry.encrypted() {
                return Err(DocumentError::Protected);
            }
            declared = declared
                .checked_add(entry.size())
                .filter(|&size| size <= limits.unpacked_bytes)
                .ok_or(DocumentError::UnpacksTooLarge {
                    limit: limits.unpacked_bytes,
                })?;
        }
        Ok(Self {
            zip,
            unpacked: 0,
            limit: limits.unpacked_bytes,
            xml_remaining: Rc::new(Cell::new(xml::TREE_BUDGET)),
            types: ContentTypes::default(),
        })
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.zip.index_for_name(name).is_some()
    }

    pub(crate) fn entry_size(&self, name: &str) -> Result<u64> {
        let index = self
            .zip
            .index_for_name(name)
            .ok_or_else(|| damaged("missing ZIP entry"))?;
        Ok(self.zip.by_index_data(index).map_err(zip_error)?.size())
    }

    pub(crate) fn xml_part_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for name in self.zip.file_names() {
            let name = name.map_err(zip_error)?;
            if name
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("xml"))
                || self.types.get(&name).is_some_and(|kind| {
                    kind.ends_with("+xml") || matches!(kind, "application/xml" | "text/xml")
                })
            {
                names.push(name.into_owned());
            }
        }
        Ok(names)
    }

    pub(crate) fn xml(&mut self, name: &str) -> Result<Tree> {
        self.xml_inner(name, false)
    }

    pub(crate) fn positioned_xml(&mut self, name: &str) -> Result<Tree> {
        self.xml_inner(name, true)
    }

    pub(crate) fn position_part(&self, bytes: &[u8]) -> Result<Tree> {
        xml::parse_positioned(bytes, &self.xml_remaining)
    }

    fn xml_inner(&mut self, name: &str, positioned: bool) -> Result<Tree> {
        let file = self.zip.by_name(name).map_err(zip_error)?;
        let declared = file.size();
        let mut input = Entry {
            file,
            unpacked: &mut self.unpacked,
            limit: self.limit,
            read: 0,
            over: false,
        };
        let reader = BufReader::new(&mut input);
        let xml = if positioned {
            xml::parse_positioned(reader, &self.xml_remaining)
        } else {
            xml::parse(reader, &self.xml_remaining)
        };
        if input.over {
            return Err(DocumentError::UnpacksTooLarge { limit: self.limit });
        }
        let root = xml?;
        if input.read != declared {
            return Err(damaged("ZIP entry has the wrong length"));
        }
        Ok(root)
    }

    pub(crate) fn part_bytes(&mut self, name: &str) -> Result<Vec<u8>> {
        let file = self.zip.by_name(name).map_err(zip_error)?;
        let declared = file.size();
        let mut input = Entry {
            file,
            unpacked: &mut self.unpacked,
            limit: self.limit,
            read: 0,
            over: false,
        };
        let mut bytes = Vec::new();
        let result = input.read_to_end(&mut bytes);
        if input.over {
            return Err(DocumentError::UnpacksTooLarge { limit: self.limit });
        }
        result.map_err(|_| damaged("invalid ZIP entry"))?;
        if input.read != declared {
            return Err(damaged("ZIP entry has the wrong length"));
        }
        Ok(bytes)
    }

    pub(crate) fn ensure_unsigned(&mut self) -> std::result::Result<(), crate::EditRefusal> {
        use crate::EditRefusal;
        let mut rels = Vec::new();
        let mut names = HashSet::new();
        for index in 0..self.zip.len() {
            let entry = self.zip.by_index_data(index).map_err(zip_error)?;
            let name = entry.name().map_err(zip_error)?.into_owned();
            if name
                .split('/')
                .any(|piece| piece.eq_ignore_ascii_case("_xmlsignatures"))
                || name.rsplit('/').next().is_some_and(|file| {
                    let file = file.to_ascii_lowercase();
                    file.starts_with("vbaprojectsignature") && file.ends_with(".bin")
                })
            {
                return Err(EditRefusal::Signed);
            }
            if !names.insert(name.clone()) {
                return Err(EditRefusal::Damaged);
            }
            if name.to_ascii_lowercase().ends_with(".rels") {
                rels.push(name);
            }
        }
        for name in rels {
            let root = self.xml(&name)?;
            if !root.is(Ns::PackageRels, "Relationships") {
                return Err(EditRefusal::Damaged);
            }
            if root.children(Ns::PackageRels, "Relationship").any(|rel| {
                rel.attr(Ns::None, "Type").is_some_and(|kind| {
                    kind.split('/').any(|token| {
                        token.eq_ignore_ascii_case("digital-signature")
                            || token
                                .to_ascii_lowercase()
                                .starts_with("vbaprojectsignature")
                    })
                })
            }) {
                return Err(EditRefusal::Signed);
            }
        }
        Ok(())
    }

    pub(crate) fn typed_xml(&mut self, name: &str, expected: &str) -> Result<Tree> {
        self.typed_xml_with_places(name, expected, false)
    }

    pub(crate) fn typed_xml_with_places(
        &mut self,
        name: &str,
        expected: &str,
        positioned: bool,
    ) -> Result<Tree> {
        // A producer can supply only a generic XML default; the caller checks
        // the root element as well. A conflicting specific type isn't usable.
        if self.types.get(name).is_some_and(|kind| {
            !kind.eq_ignore_ascii_case(expected) && !kind.eq_ignore_ascii_case("application/xml")
        }) {
            return Err(damaged("wrong content type for optional part"));
        }
        self.xml_inner(name, positioned)
    }

    pub(crate) fn relationships(&mut self, source: &str) -> Result<Relationships> {
        let path = match source.rsplit_once('/') {
            Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
            None => format!("_rels/{source}.rels"),
        };
        if !self.has(&path) {
            return Ok(Relationships::default());
        }
        let root = self.xml(&path)?;
        if !root.is(Ns::PackageRels, "Relationships") {
            return Err(damaged("invalid relationships part"));
        }
        let mut result = Relationships::default();
        let mut path_budget = PathBudget::default();
        for rel in root.children(Ns::PackageRels, "Relationship") {
            let Some(kind) = rel.attr(Ns::None, "Type").and_then(relationship_kind) else {
                continue;
            };
            let external = rel.attr(Ns::None, "TargetMode") == Some("External");
            let Some(id) = rel.attr(Ns::None, "Id") else {
                if !external {
                    result.invalid_kinds.insert(kind.to_owned());
                }
                continue;
            };
            let target = rel.attr(Ns::None, "Target");
            let (entry, link) = if external {
                // A hyperlink's URL is display text only. It never names a ZIP entry.
                (
                    None,
                    target.filter(|_| kind == "hyperlink").map(str::to_owned),
                )
            } else {
                let entry = target
                    .map(|target| path_budget.resolve(source, target))
                    .transpose();
                (
                    match entry {
                        Err(DocumentError::Damaged { .. }) => None,
                        other => other?,
                    },
                    None,
                )
            };
            if let Some(previous) = result.by_id.insert(
                id.to_owned(),
                Relationship {
                    kind: kind.to_owned(),
                    entry,
                    link,
                    external,
                },
            ) {
                result.duplicate_ids.insert(id.to_owned());
                result.invalid_kinds.insert(previous.kind);
                result.invalid_kinds.insert(kind.to_owned());
            }
        }
        Ok(result)
    }

    pub(crate) fn office_main(
        &mut self,
        types: &[&str],
        unread: &mut UnreadParts,
    ) -> Result<(String, Option<String>)> {
        let content = self.xml("[Content_Types].xml")?;
        if !content.is(Ns::ContentTypes, "Types") {
            return Err(damaged("invalid content types part"));
        }
        let rels = self.relationships("")?;
        let main = rels
            .one("officeDocument")?
            .ok_or_else(|| damaged("missing main part relationship"))?;
        self.types = ContentTypes::read(&content)?;
        drop(content);
        if !self.types.get(main).is_some_and(|kind| {
            types
                .iter()
                .any(|expected| kind.eq_ignore_ascii_case(expected))
        }) {
            return Err(damaged("wrong content type for main part"));
        }
        let title = (|| {
            let Some(entry) = rels.one("core-properties")? else {
                return Ok(None);
            };
            let core = self.typed_xml(
                entry,
                "application/vnd.openxmlformats-package.core-properties+xml",
            )?;
            if !core.is(Ns::Core, "coreProperties") {
                return Err(damaged("invalid core properties part"));
            }
            Ok(core.descendant(Ns::Dc, "title").map(Node::text))
        })();
        let title = unread.recover("core properties", title)?.flatten();
        Ok((main.to_owned(), title))
    }
}

#[derive(Default)]
struct ContentTypes {
    overrides: HashMap<String, String>,
    defaults: HashMap<String, String>,
}

impl ContentTypes {
    fn read(root: &Node) -> Result<Self> {
        let mut result = Self::default();
        let mut paths = PathBudget::default();
        for node in root.elements() {
            let map = if node.is(Ns::ContentTypes, "Override") {
                let Some(path) = node.attr(Ns::None, "PartName") else {
                    continue;
                };
                let path = match paths.resolve("", path) {
                    Ok(path) => path,
                    Err(DocumentError::Damaged { .. }) => continue,
                    Err(error) => return Err(error),
                };
                result.overrides.entry(path)
            } else if node.is(Ns::ContentTypes, "Default") {
                let Some(extension) = node.attr(Ns::None, "Extension") else {
                    continue;
                };
                result.defaults.entry(extension.to_ascii_lowercase())
            } else {
                continue;
            };
            let kind = node
                .attr(Ns::None, "ContentType")
                .filter(|kind| kind.len() <= 255)
                .unwrap_or_default();
            // An empty value also represents ambiguous duplicate declarations.
            map.and_modify(String::clear)
                .or_insert_with(|| kind.to_owned());
        }
        Ok(result)
    }

    fn get(&self, part: &str) -> Option<&str> {
        self.overrides
            .get(part)
            .or_else(|| {
                let (_, extension) = part.rsplit_once('.')?;
                self.defaults.get(&extension.to_ascii_lowercase())
            })
            .map(String::as_str)
    }
}

#[derive(Default)]
pub(crate) struct Relationships {
    by_id: HashMap<String, Relationship>,
    duplicate_ids: HashSet<String>,
    invalid_kinds: HashSet<String>,
}

struct Relationship {
    kind: String,
    entry: Option<String>,
    link: Option<String>,
    external: bool,
}

impl Relationships {
    pub(crate) fn entry(&self, id: &str, kind: &str) -> Result<&str> {
        self.by_id
            .get(id)
            .filter(|rel| rel.kind == kind && !self.duplicate_ids.contains(id))
            .and_then(|rel| rel.entry.as_deref())
            .ok_or_else(|| damaged("missing or external part relationship"))
    }

    pub(crate) fn one(&self, kind: &str) -> Result<Option<&str>> {
        if self.invalid_kinds.contains(kind) {
            return Err(damaged("invalid relationship id"));
        }
        let mut entries = self
            .by_id
            .values()
            .filter(|rel| rel.kind == kind && !rel.external);
        let first = entries.next();
        if entries.next().is_some() {
            return Err(damaged("multiple relationships for one part"));
        }
        first
            .map(|rel| {
                rel.entry
                    .as_deref()
                    .ok_or_else(|| damaged("invalid part relationship target"))
            })
            .transpose()
    }

    pub(crate) fn hyperlink(&self, id: &str) -> Option<&str> {
        if self.duplicate_ids.contains(id) {
            return None;
        }
        self.by_id.get(id)?.link.as_deref()
    }
}

fn relationship_kind(uri: &str) -> Option<&str> {
    uri.strip_prefix("http://schemas.openxmlformats.org/officeDocument/2006/relationships/")
        .or_else(|| uri.strip_prefix("http://purl.oclc.org/ooxml/officeDocument/relationships/"))
        .or_else(|| {
            uri.strip_prefix(
                "http://schemas.openxmlformats.org/package/2006/relationships/metadata/",
            )
        })
}

/// A long shared base directory can expand many short relative references.
/// Count the materialized paths, rather than only the source XML bytes.
#[derive(Default)]
pub(crate) struct PathBudget(usize);

impl PathBudget {
    pub(crate) fn resolve(&mut self, source: &str, target: &str) -> Result<String> {
        let path = resolve(source, target)?;
        self.0 += path.len();
        if self.0 > 16 << 20 {
            return Err(DocumentError::ReaderEnded {
                what: "package path budget reached".into(),
            });
        }
        Ok(path)
    }
}

/// A part URL names an entry, never a path on the host. Split before decoding
/// so an encoded slash cannot turn one URI segment into several ZIP components.
pub(crate) fn resolve(source: &str, target: &str) -> Result<String> {
    let path = target.split('#').next().unwrap_or_default();
    if path.is_empty() && target.starts_with('#') && !source.is_empty() {
        return Ok(source.to_owned());
    }
    if path.is_empty()
        || path.len() > 3 * u16::MAX as usize
        || path.starts_with("//")
        || path.contains(['?', ':', '\\', '\0'])
    {
        return Err(damaged("invalid local part target"));
    }
    let (path, mut result) = if let Some(path) = path.strip_prefix('/') {
        (path, String::new())
    } else {
        (
            path,
            source
                .rsplit_once('/')
                .map_or_else(String::new, |(dir, _)| dir.to_owned()),
        )
    };
    for segment in path.split('/') {
        let segment = decode_segment(segment)?;
        match segment.as_str() {
            "" => return Err(damaged("empty part target segment")),
            "." => {}
            ".." => match result.rfind('/') {
                Some(slash) => result.truncate(slash),
                None if !result.is_empty() => result.clear(),
                None => return Err(damaged("part target leaves the package")),
            },
            _ => {
                if !result.is_empty() {
                    result.push('/');
                }
                result.push_str(&segment);
            }
        }
    }
    if result.is_empty() {
        return Err(damaged("empty part target"));
    }
    if result.len() > u16::MAX as usize {
        return Err(damaged("part target exceeds a ZIP entry name"));
    }
    Ok(result)
}

fn decode_segment(segment: &str) -> Result<String> {
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    let digit = |byte: u8| (byte as char).to_digit(16).map(|d| d as u8);
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let hi = bytes
                .next()
                .and_then(digit)
                .ok_or_else(|| damaged("invalid part URL escape"))?;
            let lo = bytes
                .next()
                .and_then(digit)
                .ok_or_else(|| damaged("invalid part URL escape"))?;
            hi * 16 + lo
        } else {
            byte
        };
        if matches!(byte, b'/' | b'\\' | b':' | 0..=31 | 127) {
            return Err(damaged("invalid part target segment"));
        }
        decoded.push(byte);
    }
    String::from_utf8(decoded).map_err(|_| damaged("part target is not UTF-8"))
}

fn zip_error(error: ZipError) -> DocumentError {
    if matches!(
        error,
        ZipError::UnsupportedArchive(ZipError::PASSWORD_REQUIRED)
    ) {
        DocumentError::Protected
    } else {
        damaged("invalid or missing ZIP entry")
    }
}

struct Entry<'a, R> {
    file: R,
    unpacked: &'a mut u64,
    limit: u64,
    read: u64,
    over: bool,
}

impl<R: Read> Read for Entry<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let remaining = (self.limit - *self.unpacked).min(buffer.len() as u64) as usize;
        if remaining == 0 {
            // Probe just one byte to distinguish an exact fit from more output.
            if self.file.read(&mut [0])? == 0 {
                return Ok(0);
            }
            self.over = true;
            return Err(std::io::Error::other("ZIP expansion limit"));
        }
        let read = self.file.read(&mut buffer[..remaining])?;
        *self.unpacked += read as u64;
        self.read += read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_expansion_counter_is_shared_and_checked_at_read() {
        let mut unpacked = 0;
        let mut buffer = [0; 8];
        for contents in [b"123".as_slice(), b"45678"] {
            let mut entry = Entry {
                file: contents,
                unpacked: &mut unpacked,
                limit: 6,
                read: 0,
                over: false,
            };
            assert_eq!(entry.read(&mut buffer).unwrap(), 3);
            if contents.len() == 3 {
                assert_eq!(entry.read(&mut buffer).unwrap(), 0);
            } else {
                assert!(entry.read(&mut buffer).is_err());
                assert!(entry.over);
            }
        }
        assert_eq!(unpacked, 6);
    }
}
