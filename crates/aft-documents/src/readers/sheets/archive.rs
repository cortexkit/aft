use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};

use sheet_xml::{
    events::{BytesStart, Event},
    Reader,
};
use zip::{read::ZipFile, ZipArchive};

use super::{budget, damaged, DocumentError};

pub(super) type Archive<'a> = ZipArchive<Cursor<&'a [u8]>>;
pub(super) type Xml<'a, 'b> = Reader<BufReader<ZipFile<'a, Cursor<&'b [u8]>>>>;

pub(super) fn inspect(
    bytes: &[u8],
    limit: u64,
) -> Result<(Archive<'_>, BTreeSet<String>), DocumentError> {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| damaged())?;
    // Two entries with one name make it ambiguous which workbook or sheet
    // owns that path. Do not recover by silently choosing one.
    if zip.has_duplicate_names() {
        return Err(damaged());
    }
    if zip.len() > crate::package::MAX_PACKAGE_ENTRIES {
        return Err(budget(limit));
    }
    let mut remaining = limit;
    let mut unread = BTreeSet::new();
    for i in 0..zip.len() {
        let entry = zip.by_index_data(i).map_err(zip_error)?;
        let declared = entry.size();
        if declared > remaining {
            return Err(budget(limit));
        }
        let raw_name = entry.name().map_err(zip_error)?;
        let name = raw_name.replace('\\', "/");
        if raw_name != name && zip.index_for_name(&name).is_some() {
            return Err(damaged());
        }
        let file = match zip.by_index(i) {
            Ok(file) => file,
            Err(error) => {
                if zip_error(error) == DocumentError::Protected {
                    return Err(DocumentError::Protected);
                }
                unread.insert(name);
                continue;
            }
        };
        let lowercase = name.to_ascii_lowercase();
        let mut bounded = file.take(remaining.saturating_add(1));
        let parsed = if lowercase.ends_with(".xml") || lowercase.ends_with(".rels") {
            valid_markup(&lowercase, &mut bounded, limit)?
        } else {
            true
        };
        // Even when markup is invalid, count the rest of the decompressed bytes
        // before any library sees the archive's declared size.
        let drained = std::io::copy(&mut bounded, &mut std::io::sink()).is_ok();
        let actual = remaining.saturating_add(1) - bounded.limit();
        if actual > remaining {
            return Err(budget(limit));
        }
        if !parsed || !drained || declared != actual {
            unread.insert(name);
        }
        remaining -= actual;
    }
    Ok((zip, unread))
}

fn valid_markup(name: &str, bounded: &mut impl Read, limit: u64) -> Result<bool, DocumentError> {
    let shared_strings = name.rsplit('/').next() == Some("sharedstrings.xml");
    let tag_limit = if name.ends_with(".rels") {
        u16::MAX as usize
    } else if shared_strings || name.rsplit('/').next() == Some("styles.xml") {
        super::MAX_CELLS
    } else {
        usize::MAX
    };
    let mut reader = Reader::from_reader(BufReader::new(bounded));
    let mut buf = Vec::new();
    let mut depth = 0u32;
    let mut tags = 0;
    let mut seen_markup = false;
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf) {
            Ok(event @ (Event::Start(_) | Event::Empty(_))) => {
                seen_markup = true;
                let tag = match &event {
                    Event::Start(tag) => {
                        depth += 1;
                        if depth > 256 {
                            return Ok(false);
                        }
                        tag
                    }
                    Event::Empty(tag) => tag,
                    _ => continue,
                };
                // Rich shared strings can have many XML runs each, but
                // calamine allocates one shared-string slot per <si>.
                if !shared_strings || tag.local_name().as_ref() == "si" {
                    tags += 1;
                }
                if tags > tag_limit {
                    return Err(budget(limit));
                }
            }
            Ok(Event::End(_)) if depth > 0 => depth -= 1,
            Ok(Event::Eof) => return Ok(depth == 0 && seen_markup),
            Ok(Event::End(_) | Event::DocType(_)) | Err(_) => return Ok(false),
            _ => {}
        }
    }
}

/// Copy the compressed entries unchanged when calamine must not see an
/// optional part it tries to parse while opening the workbook.
pub(super) fn rewrite(
    zip: &mut Archive<'_>,
    skip: &BTreeSet<String>,
    replacements: &[(String, String)],
    bound: u64,
) -> Result<Vec<u8>, DocumentError> {
    let mut writer = zip::ZipWriter::new(BoundedCursor {
        inner: Cursor::new(Vec::new()),
        bound,
    });
    for i in 0..zip.len() {
        let entry = zip.by_index_data(i).map_err(zip_error)?;
        let name = entry.name().map_err(zip_error)?.replace('\\', "/");
        if skip.contains(&name) || replacements.iter().any(|(path, _)| path == &name) {
            continue;
        }
        let file = zip.by_index_raw(i).map_err(zip_error)?;
        writer.raw_copy_file_rename(file, name).map_err(zip_error)?;
    }
    for (path, xml) in replacements {
        writer
            .start_file(path, zip::write::SimpleFileOptions::default())
            .map_err(zip_error)?;
        writer.write_all(xml.as_bytes()).map_err(|_| damaged())?;
    }
    Ok(writer.finish().map_err(zip_error)?.inner.into_inner())
}

struct BoundedCursor {
    inner: Cursor<Vec<u8>>,
    bound: u64,
}

impl Write for BoundedCursor {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.inner.position().saturating_add(data.len() as u64) > self.bound {
            return Err(std::io::Error::other(
                "spreadsheet package exceeds the copy limit",
            ));
        }
        self.inner.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for BoundedCursor {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(position)
    }
}

fn zip_error(error: zip::result::ZipError) -> DocumentError {
    if matches!(
        error,
        zip::result::ZipError::UnsupportedArchive(zip::result::ZipError::PASSWORD_REQUIRED)
    ) {
        DocumentError::Protected
    } else {
        damaged()
    }
}

pub(super) fn xml<'a, 'b>(
    zip: &'a mut Archive<'b>,
    path: &str,
) -> Result<Option<Xml<'a, 'b>>, DocumentError> {
    let Some(index) = entry_index(zip, path) else {
        return Ok(None);
    };
    let file = match zip.by_index(index) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(zip_error(error)),
    };
    let mut reader = Reader::from_reader(BufReader::new(file));
    reader.config_mut().expand_empty_elements = true;
    Ok(Some(reader))
}

pub(super) fn entry_index(zip: &Archive<'_>, path: &str) -> Option<usize> {
    // Some third-party writers use Windows separators in ZIP member names.
    zip.index_for_name(path).or_else(|| {
        path.contains('/')
            .then(|| path.replace('/', "\\"))
            .and_then(|path| zip.index_for_name(&path))
    })
}

pub(super) fn attr(event: &BytesStart<'_>, key: &str) -> Result<Option<String>, DocumentError> {
    event
        .try_get_attribute(key)
        .map_err(|_| damaged())?
        .map(|value| {
            sheet_xml::escape::unescape(&value.value)
                .map(|value| value.into_owned())
                .map_err(|_| damaged())
        })
        .transpose()
}

pub(super) fn next<'a, R: BufRead>(
    reader: &mut Reader<R>,
    buf: &'a mut Vec<u8>,
) -> Result<Event<'a>, DocumentError> {
    buf.clear();
    reader.read_event_into(buf).map_err(|_| damaged())
}

pub(super) fn package_path(owner: &str, target: &str) -> Result<String, DocumentError> {
    let mut parts = Vec::new();
    if !target.starts_with(['/', '\\']) {
        parts.extend(
            owner
                .rsplit_once('/')
                .map_or("", |(p, _)| p)
                .split('/')
                .filter(|p| !p.is_empty()),
        );
    }
    for part in target.split(['/', '\\']) {
        match part {
            ".." => {
                parts.pop().ok_or_else(damaged)?;
            }
            "" | "." => {}
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(damaged());
    }
    Ok(parts.join("/"))
}
