use std::io::{self, Read, Write};

use aft_base::line_changes::LineChange;
use serde::{Deserialize, Serialize};

use crate::edit::MAX_AUTHOR_BYTES;
use crate::{
    DocumentError, DocumentText, EditAuthor, EditNote, EditRefusal, EditRequest, EditedDocument,
    Format, Limits,
};

pub(super) type Answer = Result<DocumentText, DocumentError>;

// Text is capped at 32 MiB before JSON escaping; labels and locators also
// take space. Cap the wire representation independently on both sides.
pub(crate) const MAX_ANSWER_BYTES: usize = 256 << 20;
const MAX_HEADER_BYTES: usize = 255;
const MAX_FILE_BYTES: usize = 64 << 20;
const MAX_TEXT_BYTES: usize = 32 << 20;
pub(super) const MAX_CHANGES: usize = 1 << 20;
const CHANGE_BYTES: usize = 4 * size_of::<u32>();

#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    pub format: Format,
    pub limits: Limits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<ScanRequest>,
}

impl Request {
    pub(super) fn native(format: Format, limits: Limits) -> Self {
        Self {
            format,
            limits,
            scan: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct ScanRequest {
    pub page: u32,
    pub idle: bool,
}

#[derive(Serialize, Deserialize)]
struct Header {
    #[serde(flatten)]
    request: Request,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edit: Option<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    author: Option<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changes: Option<usize>,
}

pub(super) struct EditText {
    pub old: String,
    pub new: String,
    pub author: Option<(String, String)>,
    pub changes: Option<Vec<LineChange>>,
}

impl EditText {
    pub(super) fn borrow(&self) -> EditRequest<'_> {
        EditRequest {
            old: &self.old,
            new: &self.new,
            author: self
                .author
                .as_ref()
                .map(|(name, date)| EditAuthor { name, date }),
            changes: self.changes.as_deref(),
        }
    }
}

pub(super) struct Incoming {
    pub request: Request,
    pub bytes: Vec<u8>,
    pub edit: Option<EditText>,
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid document reader frame")
}

pub(super) fn write_request(
    mut out: impl Write,
    request: Request,
    bytes: &[u8],
    edit: Option<&EditText>,
) -> io::Result<()> {
    let lengths = edit.map(|text| [text.old.len(), text.new.len()]);
    let author = edit.and_then(|text| {
        text.author
            .as_ref()
            .map(|(name, date)| [name.len(), date.len()])
    });
    let changes = edit.and_then(|text| text.changes.as_ref().map(Vec::len));
    let header = serde_json::to_vec(&Header {
        request,
        edit: lengths,
        author,
        changes,
    })?;
    let [old, new] = lengths.unwrap_or_default();
    let [name, date] = author.unwrap_or_default();
    if header.len() > MAX_HEADER_BYTES
        || bytes.len() > MAX_FILE_BYTES
        || old > MAX_TEXT_BYTES
        || new > MAX_TEXT_BYTES
        || name.saturating_add(date) > MAX_AUTHOR_BYTES
        || changes.unwrap_or_default() > MAX_CHANGES
    {
        return Err(invalid_frame());
    }
    let length = 1
        + header.len()
        + bytes.len()
        + old
        + new
        + name
        + date
        + changes.unwrap_or_default() * CHANGE_BYTES;
    out.write_all(&(length as u32).to_le_bytes())?;
    out.write_all(&[header.len() as u8])?;
    out.write_all(&header)?;
    out.write_all(bytes)?;
    if let Some(edit) = edit {
        out.write_all(edit.old.as_bytes())?;
        out.write_all(edit.new.as_bytes())?;
        if let Some((name, date)) = &edit.author {
            out.write_all(name.as_bytes())?;
            out.write_all(date.as_bytes())?;
        }
        if let Some(changes) = &edit.changes {
            for change in changes {
                for position in [
                    change.old.start,
                    change.old.end,
                    change.new.start,
                    change.new.end,
                ] {
                    let position = u32::try_from(position).map_err(|_| invalid_frame())?;
                    out.write_all(&position.to_le_bytes())?;
                }
            }
        }
    }
    out.flush()
}

pub(super) fn read_request(mut input: impl Read) -> io::Result<Option<Incoming>> {
    let mut length = [0; 4];
    match input.read_exact(&mut length[..1]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    input.read_exact(&mut length[1..])?;
    let length = u32::from_le_bytes(length) as usize;
    if !(1..=1
        + MAX_HEADER_BYTES
        + MAX_FILE_BYTES
        + 2 * MAX_TEXT_BYTES
        + MAX_AUTHOR_BYTES
        + MAX_CHANGES * CHANGE_BYTES)
        .contains(&length)
    {
        return Err(invalid_frame());
    }
    let mut header_len = [0];
    input.read_exact(&mut header_len)?;
    let header_len = usize::from(header_len[0]);
    let payload_len = length
        .checked_sub(1 + header_len)
        .ok_or_else(invalid_frame)?;
    let mut header = [0; MAX_HEADER_BYTES];
    input.read_exact(&mut header[..header_len])?;
    let Header {
        mut request,
        edit,
        author,
        changes,
    } = serde_json::from_slice(&header[..header_len])?;
    if let Some(scan) = &request.scan {
        if !crate::SCANS_SUPPORTED
            || scan.page == 0
            || !request.format.supports_scans()
            || edit.is_some()
        {
            return Err(invalid_frame());
        }
    }
    let defaults = Limits::default();
    request.limits.file_bytes = request.limits.file_bytes.min(defaults.file_bytes);
    request.limits.unpacked_bytes = request.limits.unpacked_bytes.min(defaults.unpacked_bytes);
    request.limits.text_bytes = request.limits.text_bytes.min(defaults.text_bytes);
    let [old, new] = edit.unwrap_or_default();
    let [name, date] = author.unwrap_or_default();
    if old > request.limits.text_bytes
        || new > request.limits.text_bytes
        || name.saturating_add(date) > MAX_AUTHOR_BYTES
        || changes.unwrap_or_default() > MAX_CHANGES
        || (edit.is_none() && (author.is_some() || changes.is_some()))
    {
        return Err(invalid_frame());
    }
    let file_len = payload_len
        .checked_sub(old + new + name + date + changes.unwrap_or_default() * CHANGE_BYTES)
        .filter(|len| *len <= MAX_FILE_BYTES)
        .ok_or_else(invalid_frame)?;
    let mut bytes = vec![0; file_len];
    input.read_exact(&mut bytes)?;
    let edit = if edit.is_some() {
        let mut read_text = |size| {
            let mut buf = vec![0; size];
            input.read_exact(&mut buf)?;
            String::from_utf8(buf).map_err(|_| invalid_frame())
        };
        Some(EditText {
            old: read_text(old)?,
            new: read_text(new)?,
            author: if author.is_some() {
                Some((read_text(name)?, read_text(date)?))
            } else {
                None
            },
            changes: changes
                .map(|count| read_changes(&mut input, count))
                .transpose()?,
        })
    } else {
        None
    };
    Ok(Some(Incoming {
        request,
        bytes,
        edit,
    }))
}

fn read_changes(input: &mut impl Read, count: usize) -> io::Result<Vec<LineChange>> {
    let mut changes = Vec::with_capacity(count);
    let mut position = || {
        let mut bytes = [0; size_of::<u32>()];
        input.read_exact(&mut bytes)?;
        Ok::<_, io::Error>(u32::from_le_bytes(bytes) as usize)
    };
    for _ in 0..count {
        changes.push(LineChange {
            old: position()?..position()?,
            new: position()?..position()?,
        });
    }
    Ok(changes)
}

struct BoundedAnswer(Vec<u8>);

impl Write for BoundedAnswer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_ANSWER_BYTES - self.0.len() {
            return Err(invalid_frame());
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn write_answer(mut out: impl Write, answer: &Answer) -> io::Result<()> {
    write_json(&mut out, answer)?;
    out.flush()
}

fn write_json(mut out: impl Write, answer: &impl Serialize) -> io::Result<()> {
    let mut payload = BoundedAnswer(Vec::new());
    serde_json::to_writer(&mut payload, answer)?;
    out.write_all(&(payload.0.len() as u32).to_le_bytes())?;
    out.write_all(&payload.0)
}

pub(super) fn read_answer(input: impl Read) -> io::Result<Answer> {
    read_json(input)
}

fn read_json<T: serde::de::DeserializeOwned>(input: impl Read) -> io::Result<T> {
    read_json_with_limit(input, MAX_ANSWER_BYTES)
}

fn read_json_with_limit<T: serde::de::DeserializeOwned>(
    mut input: impl Read,
    limit: usize,
) -> io::Result<T> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    let length = u32::from_le_bytes(bytes) as usize;
    if length == 0 || length > limit {
        return Err(invalid_frame());
    }
    let mut frame = input.take(length as u64);
    let answer = serde_json::from_reader(&mut frame)?;
    if frame.limit() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(answer)
}

pub(super) type EditAnswer = Result<EditedDocument, EditRefusal>;

#[derive(Serialize)]
struct EditHeaderRef<'a> {
    text: &'a DocumentText,
    notes: &'a [EditNote],
    size: usize,
}

#[derive(Deserialize)]
struct EditHeader {
    text: DocumentText,
    notes: Vec<EditNote>,
    size: usize,
}

pub(super) fn write_edit_answer(mut out: impl Write, answer: &EditAnswer) -> io::Result<()> {
    let meta = answer.as_ref().map(|edit| EditHeaderRef {
        text: &edit.text,
        notes: &edit.notes,
        size: edit.bytes.len(),
    });
    write_json(&mut out, &meta)?;
    if let Ok(edit) = answer {
        out.write_all(&edit.bytes)?;
    }
    out.flush()
}

pub(super) fn read_edit_answer(mut input: impl Read) -> io::Result<EditAnswer> {
    let result: Result<EditHeader, EditRefusal> = read_json(&mut input)?;
    match result {
        Ok(meta) if meta.size <= MAX_FILE_BYTES => {
            let mut bytes = vec![0; meta.size];
            input.read_exact(&mut bytes)?;
            Ok(Ok(EditedDocument {
                bytes,
                text: meta.text,
                notes: meta.notes,
            }))
        }
        Ok(_) => Err(invalid_frame()),
        Err(refusal) => Ok(Err(refusal)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_wire_rejects_invalid_lengths_without_allocating_or_waiting_for_a_payload() {
        assert!(read_request(&u32::MAX.to_le_bytes()[..]).is_err());
        assert!(read_request(&[2, 0, 0, 0, 8][..]).is_err());
        assert!(read_answer(&u32::MAX.to_le_bytes()[..]).is_err());
        assert!(read_request(&[2][..]).is_err());
        assert!(read_request(&[][..]).unwrap().is_none());
    }

    #[test]
    fn document_wire_rejects_a_truncated_answer_with_valid_json() {
        let mut frame = Vec::new();
        write_answer(&mut frame, &Err(DocumentError::Protected)).unwrap();
        assert_eq!(
            read_answer(&frame[..]).unwrap(),
            Err(DocumentError::Protected)
        );
        frame[0] += 1;
        assert!(read_answer(&frame[..]).is_err());
    }

    #[test]
    fn document_edit_wire_carries_utf8_text_and_raw_zip_in_separate_fields() {
        let request = Request::native(Format::Word, Limits::default());
        let text = EditText {
            old: "one\0\n".into(),
            new: "iki\n".into(),
            author: Some(("İpek & Émile".into(), "2026-12-31T22:30:00Z".into())),
            changes: Some(vec![LineChange {
                old: 0..1,
                new: 0..1,
            }]),
        };
        let bytes = b"PK\0\xff";
        let mut frame = Vec::new();
        write_request(&mut frame, request, bytes, Some(&text)).unwrap();
        let frame = read_request(frame.as_slice()).unwrap().unwrap();
        let edit = frame.edit.unwrap();
        assert_eq!(edit.borrow().author, text.borrow().author);
        assert_eq!(edit.changes, text.changes);
        assert_eq!((edit.old, edit.new), (text.old, text.new));
        assert_eq!(frame.bytes, bytes);

        let answer = EditedDocument {
            bytes: bytes.to_vec(),
            text: crate::TextBuilder::new(0).finish(Format::Word, None),
            notes: vec![EditNote::ListNumbersChanged { count: 2 }],
        };
        let mut frame = Vec::new();
        write_edit_answer(&mut frame, &Ok(answer)).unwrap();
        assert_eq!(
            read_edit_answer(frame.as_slice()).unwrap().unwrap().bytes,
            bytes
        );
        assert!(read_edit_answer(&frame[..frame.len() - 1]).is_err());
    }
}
