//! Lines read straight from the scanned bytes, without a record of each one.

use super::TerminatorKind;

/// One line, borrowed from the bytes it stands in. It splits content and
/// terminator exactly as a [`super::RawLineRecord`] does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LineSlice<'a> {
    pub(crate) line_number: usize,
    pub(crate) content: &'a [u8],
    pub(crate) terminator: TerminatorKind,
    /// Offset of the first byte.
    pub(crate) byte_start: u64,
    /// Offset after the last byte, the terminator included.
    pub(crate) byte_end: u64,
}

/// The lines of some bytes from one line number to another, in order.
#[derive(Clone, Debug)]
pub(crate) struct LineSlices<'a> {
    bytes: &'a [u8],
    offset: usize,
    next_line: usize,
    last_line: usize,
}

impl<'a> LineSlices<'a> {
    /// Lines `first..=last`, counted from 1. Lines past the end don't exist
    /// and are not returned.
    pub(crate) fn new(bytes: &'a [u8], first: usize, last: usize) -> Self {
        let mut lines = Self {
            bytes,
            offset: 0,
            next_line: 1,
            last_line: last,
        };
        while lines.next_line < first && lines.next_line <= last && lines.offset < bytes.len() {
            lines.offset = lines.end_of_line();
            lines.next_line += 1;
        }
        lines
    }

    /// Offset after the terminator of the line that starts at `self.offset`.
    fn end_of_line(&self) -> usize {
        self.bytes[self.offset..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(self.bytes.len(), |newline| self.offset + newline + 1)
    }
}

impl<'a> Iterator for LineSlices<'a> {
    type Item = LineSlice<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_line > self.last_line || self.offset >= self.bytes.len() {
            return None;
        }
        let end = self.end_of_line();
        let line = &self.bytes[self.offset..end];
        let (content, terminator) = if let Some(content) = line.strip_suffix(b"\r\n") {
            (content, TerminatorKind::CrLf)
        } else if let Some(content) = line.strip_suffix(b"\n") {
            (content, TerminatorKind::Lf)
        } else {
            (line, TerminatorKind::None)
        };
        let slice = LineSlice {
            line_number: self.next_line,
            content,
            terminator,
            byte_start: self.offset as u64,
            byte_end: end as u64,
        };
        self.offset = end;
        self.next_line += 1;
        Some(slice)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{scan_bytes_with_request, ScanRequest};
    use super::*;

    #[test]
    fn slices_are_the_lines_a_scan_retains() {
        for bytes in [
            &b""[..],
            b"\n",
            b"\r",
            b"\r\n",
            b"a",
            b"a\r",
            b"a\n",
            b"a\r\r\nb\rc\n\nlast",
            b"\xef\xbb\xbffirst\r\n\xff second\nthird\r\n",
        ] {
            for first in 1..=6 {
                for last in [0, 1, 2, 3, 6, usize::MAX] {
                    let snapshot =
                        scan_bytes_with_request(bytes, ScanRequest::for_range(first, last))
                            .snapshot
                            .unwrap();
                    let scanned = snapshot.retained_lines.values().map(|line| LineSlice {
                        line_number: line.line_number,
                        content: line.content(),
                        terminator: line.terminator(),
                        byte_start: line.byte_start,
                        byte_end: line.byte_end,
                    });
                    assert!(
                        LineSlices::new(bytes, first, last).eq(scanned),
                        "{bytes:?} {first}..={last}"
                    );
                }
            }
        }
    }
}
