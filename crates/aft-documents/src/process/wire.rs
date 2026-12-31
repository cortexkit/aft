use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::{DocumentError, DocumentText, Format, Limits};

pub(super) type Answer = Result<DocumentText, DocumentError>;

// Text is capped at 32 MiB before JSON escaping; labels and locators also
// take space. Cap the wire representation independently on both sides.
pub(crate) const MAX_ANSWER_BYTES: usize = 256 << 20;
const MAX_HEADER_BYTES: usize = 255;
const MAX_FILE_BYTES: usize = 64 << 20;

#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    pub format: Format,
    pub limits: Limits,
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid document reader frame")
}

pub(super) fn write_request(
    mut out: impl Write,
    request: &Request,
    bytes: &[u8],
) -> io::Result<()> {
    let header = serde_json::to_vec(request)?;
    if header.len() > MAX_HEADER_BYTES || bytes.len() > MAX_FILE_BYTES {
        return Err(invalid_frame());
    }
    let length = 1 + header.len() + bytes.len();
    out.write_all(&(length as u32).to_le_bytes())?;
    out.write_all(&[header.len() as u8])?;
    out.write_all(&header)?;
    out.write_all(bytes)?;
    out.flush()
}

pub(super) fn read_request(mut input: impl Read) -> io::Result<Option<(Request, Vec<u8>)>> {
    let mut length = [0; 4];
    match input.read_exact(&mut length[..1]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    input.read_exact(&mut length[1..])?;
    let length = u32::from_le_bytes(length) as usize;
    if !(1..=1 + MAX_HEADER_BYTES + MAX_FILE_BYTES).contains(&length) {
        return Err(invalid_frame());
    }
    let mut header_len = [0];
    input.read_exact(&mut header_len)?;
    let header_len = usize::from(header_len[0]);
    let file_len = length
        .checked_sub(1 + header_len)
        .ok_or_else(invalid_frame)?;
    if file_len > MAX_FILE_BYTES {
        return Err(invalid_frame());
    }
    let mut header = [0; MAX_HEADER_BYTES];
    input.read_exact(&mut header[..header_len])?;
    let mut request: Request = serde_json::from_slice(&header[..header_len])?;
    let defaults = Limits::default();
    request.limits.file_bytes = request.limits.file_bytes.min(defaults.file_bytes);
    request.limits.unpacked_bytes = request.limits.unpacked_bytes.min(defaults.unpacked_bytes);
    request.limits.text_bytes = request.limits.text_bytes.min(defaults.text_bytes);
    let mut bytes = vec![0; file_len];
    input.read_exact(&mut bytes)?;
    Ok(Some((request, bytes)))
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
    let mut payload = BoundedAnswer(Vec::new());
    serde_json::to_writer(&mut payload, answer)?;
    out.write_all(&(payload.0.len() as u32).to_le_bytes())?;
    out.write_all(&payload.0)?;
    out.flush()
}

pub(super) fn read_answer(mut input: impl Read) -> io::Result<Answer> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    let length = u32::from_le_bytes(bytes) as usize;
    if length == 0 || length > MAX_ANSWER_BYTES {
        return Err(invalid_frame());
    }
    let mut frame = input.take(length as u64);
    let answer = serde_json::from_reader(&mut frame)?;
    if frame.limit() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(answer)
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
}
