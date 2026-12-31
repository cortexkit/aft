//! Read-only access to the named parts of an Office or EPUB package.

mod render;
mod xml;

use std::collections::HashMap;
use std::io::{BufReader, Cursor, Read};

use zip::result::ZipError;
use zip::ZipArchive;

use crate::{DocumentError, Limits};

pub(crate) use render::Line;
pub(crate) use xml::{Content, Node, Ns};

pub(crate) type Result<T> = std::result::Result<T, DocumentError>;

pub(crate) fn damaged(what: &'static str) -> DocumentError {
    DocumentError::Damaged { what: what.into() }
}

pub(crate) struct Package<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    unpacked: u64,
    limit: u64,
}

impl<'a> Package<'a> {
    pub(crate) fn open(bytes: &'a [u8], limits: &Limits, office: bool) -> Result<Self> {
        if bytes.len() as u64 > limits.file_bytes {
            return Err(DocumentError::FileTooLarge {
                limit: limits.file_bytes,
            });
        }
        if office && bytes.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
            return Err(DocumentError::Protected);
        }
        let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(zip_error)?;
        let mut declared = 0u64;
        for index in 0..zip.len() {
            // Raw access checks the headers without instantiating a decompressor.
            let entry = zip.by_index_raw(index).map_err(zip_error)?;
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
        })
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.zip.index_for_name(name).is_some()
    }

    pub(crate) fn xml(&mut self, name: &str) -> Result<Node> {
        let file = self.zip.by_name(name).map_err(zip_error)?;
        let declared = file.size();
        let mut input = Entry {
            file,
            unpacked: &mut self.unpacked,
            limit: self.limit,
            read: 0,
            over: false,
        };
        let xml = xml::parse(BufReader::new(&mut input));
        if input.over {
            return Err(DocumentError::UnpacksTooLarge { limit: self.limit });
        }
        let root = xml?;
        if input.read != declared {
            return Err(damaged("ZIP entry has the wrong length"));
        }
        Ok(root)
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
            let id = rel.required(Ns::None, "Id")?;
            let kind = rel.required(Ns::None, "Type")?;
            let target = rel.required(Ns::None, "Target")?;
            let external = rel.attr(Ns::None, "TargetMode") == Some("External");
            let kind = relationship_kind(kind).unwrap_or_default();
            let (entry, link) = if external {
                // A hyperlink's URL is display text only. It never names a ZIP entry.
                (None, (kind == "hyperlink").then(|| target.to_owned()))
            } else {
                (Some(path_budget.resolve(source, target)?), None)
            };
            if result
                .by_id
                .insert(
                    id.to_owned(),
                    Relationship {
                        kind: kind.to_owned(),
                        entry,
                        link,
                    },
                )
                .is_some()
            {
                return Err(damaged("duplicate relationship id"));
            }
        }
        Ok(result)
    }

    pub(crate) fn office_main(&mut self, types: &[&str]) -> Result<(String, Option<String>)> {
        let content = self.xml("[Content_Types].xml")?;
        if !content.is(Ns::ContentTypes, "Types") {
            return Err(damaged("invalid content types part"));
        }
        let rels = self.relationships("")?;
        let main = rels
            .one("officeDocument")?
            .ok_or_else(|| damaged("missing main part relationship"))?;
        let mut overrides = content
            .children(Ns::ContentTypes, "Override")
            .filter(|item| {
                item.attr(Ns::None, "PartName")
                    .and_then(|path| resolve("", path).ok())
                    .as_deref()
                    == Some(main)
            });
        let (kind, duplicate) = match overrides.next() {
            None => {
                let extension = main.rsplit_once('.').map(|(_, extension)| extension);
                let mut defaults = content
                    .children(Ns::ContentTypes, "Default")
                    .filter(|item| {
                        item.attr(Ns::None, "Extension")
                            .zip(extension)
                            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
                    });
                (
                    defaults
                        .next()
                        .and_then(|item| item.attr(Ns::None, "ContentType")),
                    defaults.next().is_some(),
                )
            }
            Some(item) => (
                item.attr(Ns::None, "ContentType"),
                overrides.next().is_some(),
            ),
        };
        if duplicate || !kind.is_some_and(|kind| types.contains(&kind)) {
            return Err(damaged("wrong content type for main part"));
        }
        let title = match rels.one("core-properties")? {
            Some(entry) => self.xml(entry)?.descendant(Ns::Dc, "title").map(Node::text),
            None => None,
        };
        Ok((main.to_owned(), title))
    }
}

#[derive(Default)]
pub(crate) struct Relationships {
    by_id: HashMap<String, Relationship>,
}

struct Relationship {
    kind: String,
    entry: Option<String>,
    link: Option<String>,
}

impl Relationships {
    pub(crate) fn entry(&self, id: &str, kind: &str) -> Result<&str> {
        self.by_id
            .get(id)
            .filter(|rel| rel.kind == kind)
            .and_then(|rel| rel.entry.as_deref())
            .ok_or_else(|| damaged("missing or external part relationship"))
    }

    pub(crate) fn one(&self, kind: &str) -> Result<Option<&str>> {
        let mut entries = self
            .by_id
            .values()
            .filter(|rel| rel.kind == kind)
            .filter_map(|rel| rel.entry.as_deref());
        let first = entries.next();
        if entries.next().is_some() {
            return Err(damaged("multiple relationships for one part"));
        }
        Ok(first)
    }

    pub(crate) fn hyperlink(&self, id: &str) -> Option<&str> {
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
