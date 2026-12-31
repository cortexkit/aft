use std::io::{BufRead, BufReader, Cursor, Read};

use sheet_xml::{
    events::{BytesStart, Event},
    Reader,
};
use zip::{read::ZipFile, ZipArchive};

use super::{budget, damaged, DocumentError};

pub(super) type Archive<'a> = ZipArchive<Cursor<&'a [u8]>>;
pub(super) type Xml<'a, 'b> = Reader<BufReader<ZipFile<'a, Cursor<&'b [u8]>>>>;

pub(super) fn open(bytes: &[u8], limit: u64) -> Result<Archive<'_>, DocumentError> {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| damaged())?;
    if zip.len() > u16::MAX as usize {
        return Err(budget(limit));
    }
    let mut remaining = limit;
    for i in 0..zip.len() {
        let file = zip.by_index(i).map_err(zip_error)?;
        let declared = file.size();
        if declared > remaining {
            return Err(budget(limit));
        }
        let name = file.name().map_err(zip_error)?.to_ascii_lowercase();
        let xml = name.ends_with(".xml") || name.ends_with(".rels");
        let shared_strings = name.rsplit('/').next() == Some("sharedstrings.xml");
        let tag_limit = if name.ends_with(".rels") {
            u16::MAX as usize
        } else if shared_strings || name.rsplit('/').next() == Some("styles.xml") {
            super::MAX_CELLS
        } else {
            usize::MAX
        };
        let mut bounded = file.take(remaining.saturating_add(1));
        if xml {
            let mut reader = Reader::from_reader(BufReader::new(&mut bounded));
            let mut buf = Vec::new();
            let mut depth = 0u32;
            let mut tags = 0;
            loop {
                buf.clear();
                match reader.read_event_into(&mut buf) {
                    Ok(event @ (Event::Start(_) | Event::Empty(_))) => {
                        let tag = match &event {
                            Event::Start(tag) => {
                                depth += 1;
                                if depth > 256 {
                                    return Err(damaged());
                                }
                                tag
                            }
                            Event::Empty(tag) => tag,
                            _ => unreachable!(),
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
                    Ok(Event::End(_)) => depth = depth.checked_sub(1).ok_or_else(damaged)?,
                    Ok(Event::DocType(_)) => return Err(damaged()),
                    Ok(Event::Eof) if depth == 0 => break,
                    Ok(Event::Eof) | Err(_) => {
                        return Err(if bounded.limit() == 0 {
                            budget(limit)
                        } else {
                            damaged()
                        });
                    }
                    _ => {}
                }
            }
        } else {
            std::io::copy(&mut bounded, &mut std::io::sink()).map_err(|_| damaged())?;
        }
        let actual = remaining.saturating_add(1) - bounded.limit();
        if actual > remaining {
            return Err(budget(limit));
        }
        if declared != actual {
            return Err(damaged());
        }
        remaining -= actual;
    }
    Ok(zip)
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
    let file = match zip.by_name(path) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(zip_error(error)),
    };
    let mut reader = Reader::from_reader(BufReader::new(file));
    reader.config_mut().expand_empty_elements = true;
    Ok(Some(reader))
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
    if !target.starts_with('/') {
        parts.extend(
            owner
                .rsplit_once('/')
                .map_or("", |(p, _)| p)
                .split('/')
                .filter(|p| !p.is_empty()),
        );
    }
    for part in target.split('/') {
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
